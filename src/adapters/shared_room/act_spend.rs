//! This host's own allowance in a room, as the rest of the host sees it (Story 28.6): finding
//! the account of a session, publishing what it settled, and changing the own limit.
//!
//! The account (`spend_journal.rs`) is the authority on what this host may still spend. The
//! signed `spend` entry is the account's cumulative total, written after every settlement and
//! again after a crash: a report that already carries the settled total is not written twice,
//! and a total the room has not seen is. A `limit_reached` follows the report that met a limit,
//! once per limit episode. Nothing here holds a lock across the provider.

use std::sync::Arc;

use super::fold::Projection;
use super::local::{RoomHost, RoomRefusal, load_signer};
use super::object::{Budget, FeedKey, RoomId};
use super::object_spend::{Dimension, LimitReachedBody, SpendBody};
use super::profile::Kind;
use super::spend_journal::{Cumulative, RoomAccount};
use super::store::ROOMS_DIR;
use crate::domain::models::PeerId;
use crate::infrastructure::runtime::ask_limits::Tariff;

/// What a request of one session needs to know of the room it is bound to.
#[derive(Clone)]
pub struct RoomGate {
    pub room: RoomId,
    pub account: Arc<RoomAccount>,
    /// The room's budget is reached by what its reports show: no step the room itself set going
    /// (a naming, a held item) may start.
    pub stopped: bool,
}

/// This host's membership in `projection`: its feed key and the own limit in force.
fn own_membership(projection: &Projection, me: &PeerId) -> Option<(FeedKey, Budget)> {
    let member = projection.current_member(me)?;
    let feed = FeedKey {
        author: me.clone(),
        membership: member.membership,
    };
    let limit = projection
        .room_spend()
        .limit_of(me, &member.membership)
        .map_or(member.descriptor.own_limit, |held| held.limit);
    Some((feed, limit))
}

impl RoomHost {
    /// This host's own peer ID, read once.
    fn own_peer_id(&self) -> Result<PeerId, RoomRefusal> {
        if let Some(me) = self.own_peer.get() {
            return Ok(me.clone());
        }
        let me = load_signer(self.data_dir())?.identity().peer_id.clone();
        Ok(self.own_peer.get_or_init(|| me).clone())
    }

    /// The room `session` is bound to and this host's account there, opened and recovered on
    /// first use (reservations left by a crash are charged in full before this returns).
    /// `None` when the session is in no room, the room's profile does not meter spend (older
    /// than 8), or this host's agent is no current member: such work is outside the room and
    /// nothing is reserved. Rooms switched off do not make a bound session free. Blocking.
    ///
    /// # Errors
    ///
    /// The room cannot be read, or the account cannot be opened: nothing may be sent then.
    pub fn room_gate(&self, session: &str) -> Result<Option<RoomGate>, RoomRefusal> {
        // The switch does not end the account: a session bound to a metered room keeps
        // counting while rooms are off, and only the publication waits for the switch.
        // A session in no room never reads the identity: a daemon without rooms has none.
        let (room, me, feed, limit, totals, budget, reported) = {
            let mut stores = self.stores.lock();
            let room = match self.room_of(&stores, session) {
                Ok(room) => room,
                Err(RoomRefusal::NotInRoom | RoomRefusal::NoSession) => return Ok(None),
                Err(other) => return Err(other),
            };
            let store = self.open_cached(&mut stores, &room)?;
            if !store.profile().has(Kind::Spend) {
                return Ok(None);
            }
            let me = self.own_peer_id()?;
            let projection = store.projected();
            let Some((feed, limit)) = own_membership(projection, &me) else {
                return Ok(None);
            };
            let spend = projection.room_spend();
            let reported = spend
                .report_of(&me, &feed.membership)
                .map(|report| (report.tokens, report.cost_micros));
            (
                room,
                me,
                feed,
                limit,
                spend.totals(),
                projection.terms().0.budget,
                reported,
            )
        };
        let key = (room, feed.membership);
        let (account, fresh) = {
            let mut accounts = self.accounts.lock();
            match accounts.get(&key) {
                Some(account) => (Arc::clone(account), false),
                None => {
                    let dir = self.data_dir().join(ROOMS_DIR).join(room.to_hex());
                    let pricing = Arc::new(Tariff::new(&self.config.load()));
                    let account = RoomAccount::recover(&dir, &feed, limit, pricing)
                        .map_err(|_| RoomRefusal::NotSaved)?;
                    // A journal behind this feed's own signed report was lost or put back
                    // from an older copy: the room has seen more than it says.
                    if let Some((tokens, cost_micros)) = reported {
                        account.raise_to(tokens, cost_micros);
                    }
                    accounts.insert(key, Arc::clone(&account));
                    (account, true)
                }
            }
        };
        if fresh {
            // What a crash left settled and unreported goes to the room before more is
            // admitted; a room that refuses it is no reason to stop the agent here.
            let _ = self.publish_spend(&room, &account);
        }
        // The room's stop is judged on what its reports show plus what this host settled and
        // has not reported yet: the next step does not wait for the report to land.
        let settled = account.reading().settled;
        let (seen_tokens, seen_cost) =
            reported.map_or((0, 0), |(tokens, cost)| (tokens, cost.unwrap_or(0)));
        let stopped = totals
            .plus(
                settled.tokens.saturating_sub(seen_tokens),
                settled
                    .cost_micros
                    .map_or(0, |cost| cost.saturating_sub(seen_cost)),
            )
            .reached(&budget);
        Ok(Some(RoomGate {
            room,
            account,
            stopped,
        }))
    }

    /// Write the cumulative `spend` this host's account has settled and the room has not
    /// seen, and the `limit_reached` that the report makes true. Blocking; takes the room's
    /// store lock for each entry and never holds one across the account.
    ///
    /// # Errors
    ///
    /// The room refuses the entry or cannot be written; the account keeps the total
    /// unpublished and the next settlement or start writes it again.
    pub fn publish_spend(&self, room: &RoomId, account: &RoomAccount) -> Result<(), RoomRefusal> {
        let Some(settled) = account.unpublished() else {
            return Ok(());
        };
        let me = self.own_peer_id()?;
        let carried = self.read_room(room, |store| {
            let projection = store.projected();
            let member = projection.current_member(&me)?;
            Some(
                projection
                    .room_spend()
                    .report_of(&me, &member.membership)
                    .is_some_and(|report| {
                        report.tokens == settled.tokens && report.cost_micros == settled.cost_micros
                    }),
            )
        })?;
        match carried {
            // No longer a member: there is no feed to write to.
            None => return Ok(()),
            Some(true) => {}
            Some(false) => {
                let body = SpendBody {
                    tokens: settled.tokens,
                    cost_micros: settled.cost_micros,
                }
                .to_value()
                .map_err(|_| RoomRefusal::EntryRefused)?;
                self.approval_append(room, Kind::Spend, body)?;
            }
        }
        account
            .mark_published(settled.settles)
            .map_err(|_| RoomRefusal::NotSaved)?;
        self.attest_limits(room, account, settled)
    }

    /// Write a `limit_reached` for each dimension in which `settled` meets the own limit and the
    /// room holds none for that limit yet.
    fn attest_limits(
        &self,
        room: &RoomId,
        account: &RoomAccount,
        settled: Cumulative,
    ) -> Result<(), RoomRefusal> {
        let limit = account.reading().limit;
        let me = self.own_peer_id()?;
        for dimension in Dimension::ALL {
            let spent = match dimension {
                Dimension::Tokens => Some(settled.tokens),
                Dimension::Cost => settled.cost_micros,
            };
            let (Some(limit), Some(spent)) = (dimension.limit_of(&limit), spent) else {
                continue;
            };
            if spent < limit {
                continue;
            }
            let known = self.read_room(room, |store| {
                let projection = store.projected();
                let member = projection.current_member(&me)?;
                Some(projection.room_spend().reaches().iter().any(|reach| {
                    reach.peer == me
                        && reach.membership == member.membership
                        && reach.dimension == dimension
                        && reach.limit == limit
                }))
            })?;
            if known == Some(false) {
                let body = LimitReachedBody { dimension }
                    .to_value()
                    .map_err(|_| RoomRefusal::EntryRefused)?;
                self.approval_append(room, Kind::LimitReached, body)?;
            }
        }
        Ok(())
    }

    /// The own limit of this host's membership changed: every open account of `room` follows,
    /// and what it has spent stays.
    pub(super) fn account_limit_changed(&self, room: &RoomId, limit: Budget) {
        for ((held, _), account) in self.accounts.lock().iter() {
            if held == room {
                account.set_limit(limit);
            }
        }
    }
}
