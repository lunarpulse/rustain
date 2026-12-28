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

use super::super::fold_authority::{Effect, MemberRec, Walked};
use super::super::fold_graph::{Body, Graph};
use super::super::object::{Actor, ChatBodyV5, EntryHash, WakeClass};
use super::super::object_spend::StopReason;
use super::super::profile::{Kind, Profile};
use super::decided::{self, Decided};
use super::items::{Items, Work};
use super::spend::{RoomSpend, SpendFold, WakeHold};
use super::{EntryStatus, Member, Projection, VoidReason, void};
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

/// What the talk rules found, kept in the projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Talk {
    /// The member the last valid `mediator` entry chose: index into the memberships.
    chosen: Option<(usize, PeerId)>,
    pub(super) mediator: PeerId,
    pub(super) summaries: Vec<Summary>,
    pub(super) proposals: Vec<CloseProposal>,
    pub(super) wakes: Vec<Wake>,
    /// Items, holders, contributions and discussions: empty in a profile without items.
    pub(super) items: Items,
    /// Bundles, conflicts, disagreements and what was decided about them.
    pub(super) decided: Decided,
    /// What the room spent and each member's own limit.
    pub(super) spend: RoomSpend,
    /// The wake holds, released or not.
    pub(super) holds: Vec<WakeHold>,
}

impl Talk {
    /// The mediator the whole record gives: the member of the last valid `mediator` entry if it
    /// still holds a place, else the creator the record ends with.
    pub(super) fn settle(&mut self, members: &[Member]) {
        if let Some((index, peer)) = &self.chosen
            && members.get(*index).is_some_and(|member| member.holds_place)
        {
            self.mediator = peer.clone();
        }
        self.items.settle(members);
        self.spend.settle(members);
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

/// The item a chat belongs to: `None` for the room's discussion and for a chat of a profile
/// without items.
pub(super) fn chat_item(body: &Body) -> Option<EntryHash> {
    match body {
        Body::ChatTalk(chat) => chat.item,
        _ => None,
    }
}

/// Whether a membership still held a place in the causal past of `at`: no removal, succession
/// or valid `leave` of its own is in it.
fn holds_in_past(
    graph: &Graph<'_>,
    clocks: &Clocks,
    verdict: &[EntryStatus],
    record: &MemberRec,
    at: usize,
) -> bool {
    let ended = record
        .removed
        .iter()
        .chain(record.ended_by.iter())
        .any(|&entry| clocks.sees(graph, at, entry));
    let left = record.feed.is_some_and(|feed| {
        graph.leaves.iter().any(|&leave| {
            graph.nodes[leave].feed == feed
                && verdict[leave] == EntryStatus::Valid
                && clocks.sees(graph, at, leave)
        })
    });
    !ended && !left
}

/// For every entry, how many entries of each *asked-about* feed lie in its causal past, itself
/// included. The judge asks only about entries of the creator's feed and of the feeds of
/// memberships the walk admitted, so those are the columns: a held join of a feed nobody was
/// admitted into costs nothing, however many a member writes.
struct Clocks {
    /// The column of each feed of the graph; `None` for a feed nothing is asked about.
    column: Vec<Option<usize>>,
    width: usize,
    rows: Vec<u32>,
}

impl Clocks {
    fn build(graph: &Graph<'_>, asked: impl IntoIterator<Item = usize>) -> Self {
        let mut column = vec![None; graph.feeds.len()];
        let mut width = 0;
        for feed in std::iter::once(0).chain(asked) {
            if let Some(slot @ None) = column.get_mut(feed) {
                *slot = Some(width);
                width += 1;
            }
        }
        let mut rows = vec![0u32; graph.nodes.len() * width];
        for &node in &graph.order {
            let head = graph.nodes[node].entry.entry();
            for cause in head.prev.iter().chain(head.deps.iter()) {
                let Some(&from) = graph.by_hash.get(cause) else {
                    continue;
                };
                for col in 0..width {
                    let seen = rows[from * width + col];
                    let slot = &mut rows[node * width + col];
                    *slot = (*slot).max(seen);
                }
            }
            if let Some(col) = column[graph.nodes[node].feed] {
                let own = u32::try_from(graph.nodes[node].seq + 1).unwrap_or(u32::MAX);
                let slot = &mut rows[node * width + col];
                *slot = (*slot).max(own);
            }
        }
        Self {
            column,
            width,
            rows,
        }
    }

    /// Whether `target` is in the causal past of `of`, `of` itself excluded. `target` is in an
    /// asked-about feed: the judge asks of nothing else.
    fn sees(&self, graph: &Graph<'_>, of: usize, target: usize) -> bool {
        let wanted = &graph.nodes[target];
        let Some(col) = self.column[wanted.feed] else {
            return false;
        };
        of != target && u64::from(self.rows[of * self.width + col]) > wanted.seq
    }

    /// How many feeds the table has a column for.
    #[cfg(test)]
    fn width(&self) -> usize {
        self.width
    }
}

/// What the judge asks of the causal past of an entry: whether one entry has another in it,
/// the creator and the mediator the entry was written under, and whether a membership still held
/// a place.
pub(super) struct Past<'a, 'g> {
    pub(super) graph: &'a Graph<'g>,
    pub(super) walked: &'a Walked,
    clocks: Clocks,
    /// The valid `mediator` entries of the room: (step of the chain, membership chosen).
    mediations: Vec<(usize, usize)>,
}

impl Past<'_, '_> {
    /// Whether `target` is in the causal past of `of`, `of` itself excluded.
    pub(super) fn sees(&self, of: usize, target: usize) -> bool {
        self.clocks.sees(self.graph, of, target)
    }

    /// The creator `node` was written under.
    pub(super) fn creator(&self, node: usize) -> &PeerId {
        let walk = &self.walked.walk;
        &walk.state(self.graph.chain_pos(&walk.chain, node)).creator
    }

    /// Whether `record` still held a place in the causal past of `node`.
    pub(super) fn holds(&self, verdict: &[EntryStatus], record: &MemberRec, node: usize) -> bool {
        holds_in_past(self.graph, &self.clocks, verdict, record, node)
    }

    /// The room's mediator that `node`'s causal past knows: the member of the last `mediator`
    /// entry in it if that member still held a place there, else the creator the entry was
    /// written under.
    pub(super) fn mediator(&self, verdict: &[EntryStatus], node: usize) -> PeerId {
        let walk = &self.walked.walk;
        let creator = self.creator(node);
        // The last `mediator` step in the past, by what the entry sees and not by position: with
        // two sealed branches the chain has no prefix to search.
        let Some(&(_, member)) = self
            .mediations
            .iter()
            .rfind(|&&(step, _)| self.graph.seen_by(walk.chain.steps[step].node, node))
        else {
            return creator.clone();
        };
        let record = &walk.members[member];
        if self.holds(verdict, record, node) {
            record.peer.clone()
        } else {
            creator.clone()
        }
    }

    /// A valid chat of this room that `of` has in its past.
    pub(super) fn chat(
        &self,
        verdict: &[EntryStatus],
        of: usize,
        hash: &EntryHash,
    ) -> Option<usize> {
        let &found = self.graph.by_hash.get(hash)?;
        (matches!(self.graph.nodes[found].body, Body::ChatTalk(_))
            && verdict[found] == EntryStatus::Valid
            && self.sees(of, found))
        .then_some(found)
    }

    pub(super) fn names_author(&self, chat: usize, author: &PeerId) -> bool {
        chat_parts(&self.graph.nodes[chat].body)
            .is_some_and(|(_, names, _)| names.binary_search(author).is_ok())
    }
}

/// Judge the talk entries of `graph` in room order and collect what the projection shows.
///
/// `verdict` holds what the creator's feed and the member feeds decided; only a valid talk
/// entry is judged here.
pub(super) fn judge(
    graph: &Graph<'_>,
    profile: Profile,
    walked: &Walked,
    verdict: &mut [EntryStatus],
) -> Talk {
    let walk = &walked.walk;
    let mut talk = Talk {
        chosen: None,
        mediator: walk.latest().creator.clone(),
        summaries: Vec::new(),
        proposals: Vec::new(),
        wakes: Vec::new(),
        items: Items::default(),
        decided: Decided::default(),
        spend: RoomSpend::default(),
        holds: Vec::new(),
    };
    if !profile.has(Kind::Mediator) {
        return talk;
    }

    // The valid `mediator` entries are steps of the creator's chain: each with the membership
    // it chose, the one that stood at the entry.
    let mut mediations: Vec<(usize, usize)> = Vec::new();
    for (index, step) in walk.chain.steps.iter().enumerate() {
        let (Effect::Mediator, Some(peer)) = (step.effect, step.member.as_ref()) else {
            continue;
        };
        let chosen = walk.members.iter().position(|record| {
            record.peer == *peer
                && record
                    .join
                    .is_none_or(|join| graph.seen_by(join, step.node))
                && record.active(graph, &walked.leaves, step.node)
        });
        if let Some(member) = chosen {
            mediations.push((index, member));
            talk.chosen = Some((member, peer.clone()));
        }
    }

    let judged = |body: &Body, actor: Actor| match body {
        Body::ChatTalk(chat) => actor == Actor::Agent || chat.item.is_some(),
        Body::Summary(_)
        | Body::Proposal(_)
        | Body::Wake(_)
        | Body::Item(_)
        | Body::Take(_)
        | Body::Release(_)
        | Body::Contribution(_)
        | Body::DiscussionClose(_)
        | Body::Bundle(_)
        | Body::BundleAccept(_)
        | Body::SendBack(_)
        | Body::Decision(_)
        | Body::Spend(_)
        | Body::Limit(_)
        | Body::LimitReached(_)
        | Body::ForceClose(_)
        | Body::Reopen(_)
        | Body::Hold(_)
        | Body::HoldRelease(_)
        | Body::ItemMediator(_) => true,
        _ => false,
    };
    let any = graph.order.iter().any(|&node| {
        let this = &graph.nodes[node];
        verdict[node] == EntryStatus::Valid && judged(&this.body, this.entry.entry().actor)
    });
    if !any {
        return talk;
    }

    let past = Past {
        graph,
        walked,
        clocks: Clocks::build(graph, walk.members.iter().filter_map(|record| record.feed)),
        mediations,
    };
    let mut work = Work::prepare(&past, verdict, profile.has(Kind::Item));
    let mut spend = SpendFold::default();

    let mut answers: BTreeMap<(PeerId, EntryHash), u8> = BTreeMap::new();
    let mut woken: BTreeMap<(PeerId, EntryHash), u8> = BTreeMap::new();
    for &node in &graph.order {
        if verdict[node] != EntryStatus::Valid {
            continue;
        }
        let this = &graph.nodes[node];
        let head = this.entry.entry();
        match &this.body {
            Body::ChatTalk(chat) => {
                let item = match work.gate(&past, node, chat.item.as_ref()) {
                    Ok(item) => item,
                    Err(found) => {
                        verdict[node] = found;
                        continue;
                    }
                };
                if head.actor == Actor::Agent {
                    let mediator = work.mediator(&past, verdict, node, item);
                    if let Some(found) =
                        judge_agent_chat(&past, verdict, node, chat, &mediator, &mut answers)
                    {
                        verdict[node] = found;
                        continue;
                    }
                }
                if let Some(item) = item {
                    work.note_chat(&past, node, item, &chat.names);
                }
            }
            Body::Contribution(body) => {
                if let Some(found) = work.contribute(&past, node, body) {
                    verdict[node] = found;
                }
            }
            Body::DiscussionClose(body) => {
                if let Some(found) = work.answer(&past, verdict, node, body) {
                    verdict[node] = found;
                }
            }
            Body::Terms(_) => spend.on_terms(&past, node),
            Body::Spend(_)
            | Body::Limit(_)
            | Body::LimitReached(_)
            | Body::Hold(_)
            | Body::HoldRelease(_) => spend.judge(&past, verdict, node),
            Body::ForceClose(body) => {
                let proven = body.reason == StopReason::Budget && spend.budget_proven(&past, node);
                match work.force_close(&past, verdict, node, body, proven) {
                    Some(found) => verdict[node] = found,
                    None => spend.note_forced(graph, node, body),
                }
            }
            Body::Reopen(body) => {
                let stopped = spend.budget_proven(&past, node);
                if let Some(found) = work.reopen(&past, verdict, node, body, stopped) {
                    verdict[node] = found;
                }
            }
            Body::Summary(body) => {
                if past.mediator(verdict, node) != head.author {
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
                // A discussion is an item's, or the reply chain of a chat; an item has the
                // mediator of its own when it has one.
                let item = work.discussion(&past, node, &body.discussion);
                if work.mediator(&past, verdict, node, item) != head.author {
                    verdict[node] = void(VoidReason::NotMediator, None);
                    continue;
                }
                let opener = match item {
                    Some(item) => work.opener(item).clone(),
                    None => {
                        let Some(discussion) = past.chat(verdict, node, &body.discussion) else {
                            verdict[node] =
                                void(VoidReason::UnknownDiscussion, Some(body.discussion));
                            continue;
                        };
                        opener_of(graph, verdict, discussion)
                    }
                };
                talk.proposals.push(CloseProposal {
                    entry: this.hash,
                    author: head.author.clone(),
                    actor: head.actor,
                    at_ms: head.at_ms,
                    discussion: body.discussion,
                    note: body.note.clone(),
                    opener,
                });
            }
            Body::Wake(body) => {
                let Some(naming) = past.chat(verdict, node, &body.naming) else {
                    verdict[node] = void(VoidReason::UnknownReply, Some(body.naming));
                    continue;
                };
                if !past.names_author(naming, &head.author) {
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
    let (found, returned) = decided::judge(&past, &work, verdict);
    talk.decided = found;
    talk.items = work.finish(&past, &returned);
    (talk.spend, talk.holds) = spend.finish(graph);
    talk
}

/// The void verdict of an agent's chat, or `None` when it is valid: it answers a valid chat in
/// its past that names its author (at most [`MAX_ANSWERS`] times), or its author is `mediator`.
fn judge_agent_chat(
    past: &Past<'_, '_>,
    verdict: &[EntryStatus],
    node: usize,
    chat: &ChatBodyV5,
    mediator: &PeerId,
    answers: &mut BTreeMap<(PeerId, EntryHash), u8>,
) -> Option<EntryStatus> {
    let author = &past.graph.nodes[node].entry.entry().author;
    let reply = match &chat.reply_to {
        Some(target) => match past.chat(verdict, node, target) {
            Some(found) => Some((*target, found)),
            None => return Some(void(VoidReason::UnknownReply, Some(*target))),
        },
        None => None,
    };
    if mediator == author {
        return None;
    }
    match reply {
        Some((target, found)) if past.names_author(found, author) => {
            let count = answers.entry((author.clone(), target)).or_insert(0);
            if *count >= MAX_ANSWERS {
                Some(void(VoidReason::Unaddressed, Some(target)))
            } else {
                *count += 1;
                None
            }
        }
        other => Some(void(
            VoidReason::Unaddressed,
            other.map(|(target, _)| target),
        )),
    }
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::Clocks;
    use crate::adapters::shared_room::authority_tests::{Feed, Room3, V3, admit};
    use crate::adapters::shared_room::fold_authority::walk;
    use crate::adapters::shared_room::fold_graph::Graph;
    use crate::adapters::shared_room::object::VerifiedEntry;
    use crate::adapters::shared_room::profile::Profile;
    use crate::adapters::shared_room::tests::{set_of, signer};

    /// A member who writes a join and a first entry for every key she can make backs hundreds of
    /// feeds that no membership was admitted into. The judge's clock table has a column for the
    /// creator's feed and the admitted memberships' feeds only, so those feeds cost it nothing.
    #[test]
    fn the_clock_table_has_a_column_for_admitted_feeds_only() {
        const JUNK: u8 = 200;
        let mut room = Room3::new();
        let (mut mina, mina_invite, mina_join) = room.admit(&signer(2), "Mina");
        let appoint = room.kira.appoint(&[], &mina.peer());
        let withdraw = room.kira.withdraw(&[], &mina.peer());
        let terms = room.terms.clone();
        let mut all: Vec<VerifiedEntry> =
            vec![mina_invite, mina_join, appoint.clone(), withdraw.clone()];
        for seed in 0..JUNK {
            let junk = signer(20 + seed);
            let (invite, join) = admit(&terms, &mut mina, &[&appoint, &withdraw], &junk, "Nobody");
            let first = Feed::member(junk, &join).say(&[], "let me in");
            all.extend([invite, join, first]);
        }
        let refs: Vec<&VerifiedEntry> = all.iter().collect();
        let set = set_of(&room.genesis, &refs);
        let profile = Profile::for_genesis(V3).expect("profile 3");
        let graph = Graph::build(&set, profile);
        let walked = walk(&set, &graph, profile, true, &BTreeMap::new());
        let clocks = Clocks::build(
            &graph,
            walked.walk.members.iter().filter_map(|record| record.feed),
        );
        assert!(
            graph.feeds.len() > usize::from(JUNK),
            "the junk feeds are in the graph"
        );
        assert!(
            clocks.width() <= 3,
            "{} columns for {JUNK} junk feeds",
            clocks.width()
        );
    }
}
