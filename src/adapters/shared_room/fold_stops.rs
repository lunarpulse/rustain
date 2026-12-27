//! Stopping and reopening a discussion (Story 28.6, unit 4): the `force_close` entry a host
//! writes when a discussion reaches its length or the room reaches its budget, and the opener's
//! `reopen` of a manual or length close.
//!
//! Both are judged in the causal past of the entry, never in arrival order:
//!
//! - A `force_close` is valid for an item whose discussion stands open in its past. It names
//!   the epoch it closes (the number of reopenings in its past) and one reason. For `Length`
//!   its past holds at least [`LENGTH_LIMIT`] valid chats of the discussion since its last
//!   opening, that is the `item` or the last reopening in the past, whoever the chats named.
//!   For `Budget` the caller proved from the signed spend in the entry's past that the room
//!   budget was reached.
//! - A `reopen` is valid from the opener of the item. It names one closing in its past that
//!   is a manual or a length close and that no reopening undid. It is void while a contribution
//!   or a budget stop stands in its past, and while the room is stopped by its budget, so a
//!   racing reopen cannot undo either.
//!
//! Concurrent closes of one epoch are all valid and have one effect: the discussion is closed
//! while any closing stands.

use super::{CloseReason, LENGTH_LIMIT, Past, Work};
use super::{EntryStatus, VoidReason, standing_in, void};
use crate::adapters::shared_room::object_spend::{ForceCloseBody, ReopenBody, StopReason};

impl Work {
    /// Judge a `force_close`: `Some` void, or `None` when it is valid and noted.
    pub(in crate::adapters::shared_room) fn force_close(
        &mut self,
        past: &Past<'_, '_>,
        _verdict: &[EntryStatus],
        node: usize,
        body: &ForceCloseBody,
        budget_proven: bool,
    ) -> Option<EntryStatus> {
        let Some(item) = self.known(past, node, &body.item) else {
            return Some(void(VoidReason::UnknownItem, Some(body.item)));
        };
        if let Some(closing) = self.closed_in_past(past, item, node) {
            return Some(void(
                VoidReason::DiscussionClosed,
                Some(past.graph.hash(closing)),
            ));
        }
        if usize::try_from(body.epoch).ok() != Some(self.reopened_in_past(past, item, node)) {
            return Some(void(VoidReason::StopUnfounded, Some(body.item)));
        }
        let founded = match body.reason {
            StopReason::Length => self.chats_since_opening(past, item, node) >= LENGTH_LIMIT,
            StopReason::Budget => budget_proven,
        };
        if !founded {
            return Some(void(VoidReason::StopUnfounded, Some(body.item)));
        }
        let reason = match body.reason {
            StopReason::Length => CloseReason::Length,
            StopReason::Budget => CloseReason::Budget,
        };
        self.close(past, item, node, reason);
        None
    }

    /// Judge a `reopen`: `Some` void, or `None` when it is valid and noted.
    /// `budget_stopped` is whether the signed spend in its past reached the room budget.
    pub(in crate::adapters::shared_room) fn reopen(
        &mut self,
        past: &Past<'_, '_>,
        _verdict: &[EntryStatus],
        node: usize,
        body: &ReopenBody,
        budget_stopped: bool,
    ) -> Option<EntryStatus> {
        let graph = past.graph;
        let Some(item) = self.known(past, node, &body.item) else {
            return Some(void(VoidReason::UnknownItem, Some(body.item)));
        };
        if self.recs[item].opener != graph.nodes[node].entry.entry().author {
            return Some(void(VoidReason::NotOpener, Some(body.item)));
        }
        let unreopenable = || Some(void(VoidReason::NotReopenable, Some(body.close)));
        let Some(at) = graph.by_hash.get(&body.close).copied() else {
            return unreopenable();
        };
        let closings = &self.recs[item].closings;
        let Some(named) = closings
            .iter()
            .position(|closing| closing.node == at && standing_in(past, closing, node))
        else {
            return unreopenable();
        };
        if closings[named].reason.sticky()
            || closings
                .iter()
                .any(|closing| closing.reason.sticky() && standing_in(past, closing, node))
            || budget_stopped
        {
            return unreopenable();
        }
        let rec = &mut self.recs[item];
        rec.closings[named].reopened_by.push(node);
        rec.reopens.push(node);
        None
    }

    /// How many valid reopenings of `item` the past of `node` holds: the epoch it writes in.
    fn reopened_in_past(&self, past: &Past<'_, '_>, item: usize, node: usize) -> usize {
        self.recs[item]
            .reopens
            .iter()
            .filter(|&&reopen| past.sees(node, reopen))
            .count()
    }

    /// The valid chats of `item`'s discussion in the past of `node` that were written after its
    /// last opening in that past. A feed's chats are in `seq` order, so the ones `node` sees are
    /// a prefix and the ones that saw the opening are a suffix: one binary search each.
    fn chats_since_opening(&self, past: &Past<'_, '_>, item: usize, node: usize) -> usize {
        let rec = &self.recs[item];
        let opening = rec
            .reopens
            .iter()
            .rfind(|&&reopen| past.sees(node, reopen))
            .copied()
            .unwrap_or(rec.node);
        rec.chats
            .values()
            .map(|list| {
                let seen = list.partition_point(|&chat| past.sees(node, chat));
                let before = list.partition_point(|&chat| !past.sees(chat, opening));
                seen.saturating_sub(before)
            })
            .sum()
    }

    /// The valid chats of `item` written after its last opening, and the reopenings: what the
    /// projection shows of the discussion once every entry is judged.
    pub(super) fn length_of(&self, past: &Past<'_, '_>, item: usize) -> (u32, u32) {
        let rec = &self.recs[item];
        let opening = rec.reopens.last().copied().unwrap_or(rec.node);
        let chats: usize = rec
            .chats
            .values()
            .map(|list| list.len() - list.partition_point(|&chat| !past.sees(chat, opening)))
            .sum();
        (
            u32::try_from(rec.reopens.len()).unwrap_or(u32::MAX),
            u32::try_from(chats).unwrap_or(u32::MAX),
        )
    }
}
