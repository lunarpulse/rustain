//! This host's own allowance in one room, and the private journal that makes it survive a
//! crash (Story 28.6, AD-2808).
//!
//! A [`RoomAccount`] is the spend of one membership: the settled total, and every reservation
//! still outstanding. Before a provider request leaves, the host *reserves* the worst case of
//! that request for the route that will serve it; the request is sent only when
//! `settled + outstanding + requested` fits the own limit in every dimension, and only after
//! the reservation is on disk (`fsync`). The settlement is journalled before the headroom is
//! released. So:
//!
//! - an operation whose usage was not established (no usage report, a cancelled stream, a
//!   dropped reservation, a process that died) is charged its whole reservation, once;
//! - a reservation found without a settlement at start is charged in full and settled in the
//!   journal before anything else is admitted, so a second restart finds nothing to charge;
//! - a settlement that cannot be journalled keeps its reservation outstanding: nothing is
//!   freed, and the next start charges it in full;
//! - a cost that cannot be priced is *unknown*, never zero, and stays unknown.
//!
//! The journal is `<room dir>/reservations.jsonl`, private (`0600`, no links followed), one
//! JSON line per record, each tagged with the membership it belongs to. A line of another
//! membership is left alone. A torn last line was never acknowledged (the request is sent after
//! the line is durable), so it is cut off. A damaged line anywhere else fails the account
//! closed: nothing is admitted until an operator looks at the file.
//!
//! The arithmetic (worst case, rate lookup, measured charge) is the child allowance's of Story
//! 23.7; nothing here is a sum of roster rows.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::object::{Budget, FeedKey};
use super::object_spend::Dimension;
use crate::domain::models::pricing::PricingConfig;
use crate::domain::models::usage::TokenUsage;
use crate::infrastructure::runtime::ask_limits::Tariff;
use crate::infrastructure::subagent::child_budget::{measured_charge, worst_case_micros};

/// The journal's file name in the room directory.
pub const JOURNAL_FILE: &str = "reservations.jsonl";
/// A journal above this many bytes is compacted when the account is recovered.
const COMPACT_ABOVE_BYTES: u64 = 256 * 1024;
/// A journal above this many bytes is refused: it is not ours. A start compacts anything above
/// [`COMPACT_ABOVE_BYTES`], so this bounds what one daemon life may append (hundreds of
/// thousands of requests), never what a start can fold back.
const MAX_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;
/// The single-writer lock of a room directory's journal.
const LOCK_FILE: &str = "reservations.lock";

/// Why the account did not admit or settle an operation. No variant carries text from a
/// provider, a prompt or a path.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum SpendError {
    /// The request does not fit what is left of the own limit in this dimension.
    #[error("the own limit of this room is reached")]
    Over { dimension: Dimension },
    /// The own limit is in money and the serving route has no usable price, or money spent
    /// before is unknown.
    #[error("the own money limit needs a priced route")]
    Unpriced,
    /// The journal could not be written: nothing was reserved or freed.
    #[error("the spend journal could not be written")]
    Journal,
    /// The journal is damaged: nothing is admitted.
    #[error("the spend journal is damaged")]
    Corrupt,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Record {
    /// Everything of one membership up to a compaction.
    Base {
        m: String,
        next_seq: u64,
        tokens: u64,
        cost: u64,
        cost_unknown: bool,
        settles: u64,
        published: u64,
    },
    Reserve {
        m: String,
        seq: u64,
        tokens: u64,
        cost: Option<u64>,
    },
    Settle {
        m: String,
        seq: u64,
        tokens: u64,
        cost: Option<u64>,
        measured: bool,
    },
    /// A signed report carried everything settled up to the `settles`-th settlement.
    Published { m: String, settles: u64 },
    /// A reservation given back unspent: nothing was sent to any endpoint.
    Release { m: String, seq: u64 },
}

impl Record {
    fn membership(&self) -> &str {
        match self {
            Self::Base { m, .. }
            | Self::Reserve { m, .. }
            | Self::Settle { m, .. }
            | Self::Published { m, .. }
            | Self::Release { m, .. } => m,
        }
    }
}

/// What this membership has settled: the cumulative figures a signed `spend` carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cumulative {
    pub tokens: u64,
    /// `None`: some cost is unknown.
    pub cost_micros: Option<u64>,
    /// Settlements so far: a report is current when it carries all of them.
    pub settles: u64,
}

/// A reading of the account for a screen: settled, held for work in flight, and the limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountReading {
    pub limit: Budget,
    pub settled: Cumulative,
    pub outstanding_tokens: u64,
    /// Held cost of operations in flight; operations with no price hold none.
    pub outstanding_cost_micros: u64,
}

struct State {
    limit: Budget,
    tokens: u64,
    cost: u64,
    cost_unknown: bool,
    settles: u64,
    published: u64,
    next_seq: u64,
    /// Reservations without a settlement: sequence → (tokens, cost).
    outstanding: BTreeMap<u64, (u64, Option<u64>)>,
    journal: File,
    path: PathBuf,
    /// The length of the journal as of the last complete record: a failed append cuts back to it.
    len: u64,
    /// The single-writer lock of the room directory, held while any account of it lives.
    _lock: Arc<File>,
}

/// One membership's allowance in one room.
pub struct RoomAccount {
    membership: String,
    pricing: Arc<Tariff>,
    state: Mutex<State>,
}

fn journal_error(_: std::io::Error) -> SpendError {
    SpendError::Journal
}

/// The open lock files, by path: the accounts of one room directory (one per membership) share
/// one lock, and a second process or a second host object for the same directory is refused.
static LOCKS: std::sync::OnceLock<
    Mutex<std::collections::HashMap<PathBuf, std::sync::Weak<File>>>,
> = std::sync::OnceLock::new();

/// How long a lock held by another open file description is waited for before it is refused: a
/// process forked by this one holds a copy of the descriptor until it executes, so a lock just
/// let go of can stay held for a moment.
const LOCK_TRIES: u32 = 50;
const LOCK_PAUSE: std::time::Duration = std::time::Duration::from_millis(20);

/// Take the single-writer lock of the journal in `dir`.
fn hold_lock(dir: &Path) -> Result<Arc<File>, SpendError> {
    let path = dir.join(LOCK_FILE);
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(journal_error)?;
    for attempt in 0..=LOCK_TRIES {
        {
            let mut held = LOCKS.get_or_init(Mutex::default).lock();
            if let Some(lock) = held.get(&path).and_then(std::sync::Weak::upgrade) {
                return Ok(lock);
            }
            match file.try_lock() {
                Ok(()) => {
                    let file = Arc::new(file);
                    held.retain(|_, weak| weak.strong_count() > 0);
                    held.insert(path, Arc::downgrade(&file));
                    return Ok(file);
                }
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(_)) => return Err(SpendError::Journal),
            }
        }
        if attempt < LOCK_TRIES {
            std::thread::sleep(LOCK_PAUSE);
        }
    }
    Err(SpendError::Journal)
}

fn open_append(path: &Path) -> Result<File, SpendError> {
    OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(journal_error)
}

// A test hook: the next `n` appends of this thread fail as a full disk would.
#[cfg(test)]
thread_local! {
    pub(super) static FAIL_APPENDS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn append(state: &mut State, record: &Record) -> Result<(), SpendError> {
    let mut line = serde_json::to_vec(record).map_err(|_| SpendError::Journal)?;
    line.push(b'\n');
    let written = write_line(state, &line);
    match written {
        Ok(()) => {
            state.len += line.len() as u64;
            Ok(())
        }
        Err(error) => {
            // Half a line must not be left for the next record to join: cut back to the last
            // complete one. If even that fails, the next start cuts the unfinished tail.
            let _ = state.journal.set_len(state.len);
            Err(journal_error(error))
        }
    }
}

fn write_line(state: &mut State, line: &[u8]) -> std::io::Result<()> {
    // A test hook: the next `n` appends of this thread fail half way, as a full disk would.
    #[cfg(test)]
    if FAIL_APPENDS.with(|left| {
        let now = left.get();
        left.set(now.saturating_sub(1));
        now > 0
    }) {
        state.journal.write_all(&line[..line.len() / 2])?;
        return Err(std::io::Error::other("disk full"));
    }
    state.journal.write_all(line)?;
    state.journal.sync_data()
}

impl State {
    fn settled_now(&self) -> Cumulative {
        Cumulative {
            tokens: self.tokens,
            cost_micros: (!self.cost_unknown).then_some(self.cost),
            settles: self.settles,
        }
    }

    fn outstanding_tokens(&self) -> u64 {
        self.outstanding
            .values()
            .fold(0u64, |sum, (tokens, _)| sum.saturating_add(*tokens))
    }

    fn outstanding_cost(&self) -> u64 {
        self.outstanding
            .values()
            .filter_map(|(_, cost)| *cost)
            .fold(0u64, |sum, cost| sum.saturating_add(cost))
    }

    fn charge(&mut self, tokens: u64, cost: Option<u64>) {
        self.tokens = self.tokens.saturating_add(tokens);
        match cost {
            Some(cost) => self.cost = self.cost.saturating_add(cost),
            None => self.cost_unknown = true,
        }
        self.settles += 1;
    }
}

impl RoomAccount {
    /// Open the account of `feed` from the journal in `dir` (the room's directory), charge
    /// every reservation that has no settlement in full and settle it in the journal, and
    /// return the account. `limit` is the own limit in force now (the last signed `limit`, or
    /// the descriptor's). Recovery is idempotent: a second call finds nothing to charge.
    ///
    /// # Errors
    ///
    /// The journal cannot be opened or written, or is damaged.
    pub(crate) fn recover(
        dir: &Path,
        feed: &FeedKey,
        limit: Budget,
        pricing: Arc<Tariff>,
    ) -> Result<Arc<Self>, SpendError> {
        let membership = feed.membership.to_hex();
        let path = dir.join(JOURNAL_FILE);
        let lock = hold_lock(dir)?;
        // Another account of this directory, open in this process, keeps appending to the file
        // it has open: replacing the file under it would send its records nowhere.
        let alone = Arc::strong_count(&lock) == 1;
        let mut journal = open_append(&path)?;
        let meta = journal.metadata().map_err(journal_error)?;
        if !meta.is_file() || meta.len() > MAX_JOURNAL_BYTES {
            return Err(SpendError::Corrupt);
        }
        if meta.len() == 0 {
            // A file that may be new: its directory entry is durable before any record is.
            File::open(dir)
                .and_then(|dir| dir.sync_all())
                .map_err(journal_error)?;
        }
        let mut text = Vec::new();
        journal.read_to_end(&mut text).map_err(journal_error)?;
        // A last line without its line feed was never acknowledged: cut it off, or the next
        // record would be written onto it.
        if let Some(end) = text.iter().rposition(|byte| *byte == b'\n') {
            if end + 1 < text.len() {
                text.truncate(end + 1);
                journal.set_len(end as u64 + 1).map_err(journal_error)?;
                journal.sync_all().map_err(journal_error)?;
            }
        } else if !text.is_empty() {
            text.clear();
            journal.set_len(0).map_err(journal_error)?;
            journal.sync_all().map_err(journal_error)?;
        }
        let mut state = State {
            limit,
            tokens: 0,
            cost: 0,
            cost_unknown: false,
            settles: 0,
            published: 0,
            next_seq: 0,
            outstanding: BTreeMap::new(),
            journal,
            path,
            len: text.len() as u64,
            _lock: lock,
        };
        for line in text
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let record: Record = serde_json::from_slice(line).map_err(|_| SpendError::Corrupt)?;
            if record.membership() != membership {
                continue;
            }
            apply(&mut state, record)?;
        }
        let orphans: Vec<(u64, (u64, Option<u64>))> = state
            .outstanding
            .iter()
            .map(|(seq, held)| (*seq, *held))
            .collect();
        for (seq, (tokens, cost)) in orphans {
            let record = Record::Settle {
                m: membership.clone(),
                seq,
                tokens,
                cost,
                measured: false,
            };
            append(&mut state, &record)?;
            state.outstanding.remove(&seq);
            state.charge(tokens, cost);
        }
        if alone && meta.len() > COMPACT_ABOVE_BYTES {
            compact(&mut state, &membership, &text)?;
        }
        Ok(Arc::new(Self {
            membership,
            pricing,
            state: Mutex::new(state),
        }))
    }

    /// Reserve the worst case of one request on the serving route (`provider`, `model`): at
    /// most `input_ceiling` prompt tokens and `max_output` completion tokens. The check of
    /// `settled + outstanding + requested` and the journal line are one step under one lock;
    /// the caller sends the request only after this returns.
    ///
    /// # Errors
    ///
    /// The request does not fit ([`SpendError::Over`]), a money limit meets an unpriced route
    /// ([`SpendError::Unpriced`]), or the reservation could not be made durable. Nothing is
    /// reserved then.
    pub fn reserve(
        self: &Arc<Self>,
        provider: &str,
        model: &str,
        input_ceiling: u64,
        max_output: u64,
    ) -> Result<RoomReservation, SpendError> {
        let tokens = input_ceiling.saturating_add(max_output);
        let price = self
            .pricing
            .price(provider, model)
            .filter(|rate| worst_case_micros(rate, 0, 0).is_some());
        let cost = price.and_then(|rate| worst_case_micros(rate, input_ceiling, max_output));
        let mut state = self.state.lock();
        if let Some(limit) = state.limit.tokens
            && state
                .tokens
                .saturating_add(state.outstanding_tokens())
                .checked_add(tokens)
                .is_none_or(|total| total > limit)
        {
            return Err(SpendError::Over {
                dimension: Dimension::Tokens,
            });
        }
        if let Some(limit) = state.limit.cost_micros {
            let (Some(cost), false) = (cost, state.cost_unknown) else {
                return Err(SpendError::Unpriced);
            };
            if state
                .cost
                .saturating_add(state.outstanding_cost())
                .checked_add(cost)
                .is_none_or(|total| total > limit)
            {
                return Err(SpendError::Over {
                    dimension: Dimension::Cost,
                });
            }
        }
        let seq = state.next_seq;
        let record = Record::Reserve {
            m: self.membership.clone(),
            seq,
            tokens,
            cost,
        };
        append(&mut state, &record)?;
        state.next_seq = seq + 1;
        state.outstanding.insert(seq, (tokens, cost));
        Ok(RoomReservation {
            account: Arc::clone(self),
            seq,
            tokens,
            cost,
            price: price.cloned(),
            done: false,
        })
    }

    /// Raise the settled total to at least what this feed's latest signed report says: a
    /// journal that was lost or restored from an older copy never lowers what the room has
    /// already seen. An unknown cost in the report stays unknown. Not journalled: the report is
    /// durable in the room and is read again at every start.
    pub fn raise_to(&self, tokens: u64, cost_micros: Option<u64>) {
        let mut state = self.state.lock();
        state.tokens = state.tokens.max(tokens);
        match cost_micros {
            Some(cost) => state.cost = state.cost.max(cost),
            None => state.cost_unknown = true,
        }
    }

    /// Change the own limit from now on. Spend stays; a limit below it refuses new work.
    pub fn set_limit(&self, limit: Budget) {
        self.state.lock().limit = limit;
    }

    /// The account as it stands.
    #[must_use]
    pub fn reading(&self) -> AccountReading {
        let state = self.state.lock();
        AccountReading {
            limit: state.limit,
            settled: state.settled_now(),
            outstanding_tokens: state.outstanding_tokens(),
            outstanding_cost_micros: state.outstanding_cost(),
        }
    }

    /// What is settled but not yet in a signed report: `None` when the last report carried
    /// everything. Outstanding reservations are never part of it: a reservation is not spend
    /// until it settles.
    #[must_use]
    pub fn unpublished(&self) -> Option<Cumulative> {
        let state = self.state.lock();
        (state.settles > state.published).then(|| state.settled_now())
    }

    /// Record that a signed report carried everything up to settlement `settles`.
    ///
    /// # Errors
    ///
    /// The journal could not be written; the next start publishes the same totals again.
    pub fn mark_published(&self, settles: u64) -> Result<(), SpendError> {
        let mut state = self.state.lock();
        if settles <= state.published {
            return Ok(());
        }
        let record = Record::Published {
            m: self.membership.clone(),
            settles,
        };
        append(&mut state, &record)?;
        state.published = settles;
        Ok(())
    }

    fn release_op(&self, seq: u64) -> Result<(), SpendError> {
        let mut state = self.state.lock();
        if !state.outstanding.contains_key(&seq) {
            return Ok(());
        }
        let record = Record::Release {
            m: self.membership.clone(),
            seq,
        };
        append(&mut state, &record)?;
        state.outstanding.remove(&seq);
        Ok(())
    }

    fn settle_op(
        &self,
        seq: u64,
        reserved: (u64, Option<u64>),
        price: Option<&PricingConfig>,
        measured: Option<&TokenUsage>,
    ) -> Result<(), SpendError> {
        let (tokens, cost, established) = match (measured, price) {
            (Some(usage), Some(price)) => {
                let (tokens, cost, _) =
                    measured_charge(Some(price), reserved.1.unwrap_or(0), usage);
                (tokens, Some(cost), true)
            }
            (Some(usage), None) => {
                let (tokens, _, _) = measured_charge(None, 0, usage);
                (tokens, None, true)
            }
            (None, _) => (reserved.0, reserved.1, false),
        };
        let mut state = self.state.lock();
        if !state.outstanding.contains_key(&seq) {
            return Ok(());
        }
        let record = Record::Settle {
            m: self.membership.clone(),
            seq,
            tokens,
            cost,
            measured: established,
        };
        // The settlement is durable before the headroom is released: if it cannot be written
        // the reservation stays outstanding, counted in full.
        append(&mut state, &record)?;
        state.outstanding.remove(&seq);
        state.charge(tokens, cost);
        Ok(())
    }
}

fn apply(state: &mut State, record: Record) -> Result<(), SpendError> {
    match record {
        Record::Base {
            next_seq,
            tokens,
            cost,
            cost_unknown,
            settles,
            published,
            ..
        } => {
            state.next_seq = state.next_seq.max(next_seq);
            state.tokens = tokens;
            state.cost = cost;
            state.cost_unknown = cost_unknown;
            state.settles = settles;
            state.published = published;
        }
        Record::Reserve {
            seq, tokens, cost, ..
        } => {
            if state.outstanding.insert(seq, (tokens, cost)).is_some() || seq < state.next_seq {
                return Err(SpendError::Corrupt);
            }
            state.next_seq = seq + 1;
        }
        Record::Settle {
            seq, tokens, cost, ..
        } => {
            if state.outstanding.remove(&seq).is_none() {
                return Err(SpendError::Corrupt);
            }
            state.charge(tokens, cost);
        }
        Record::Published { settles, .. } => state.published = state.published.max(settles),
        Record::Release { seq, .. } => {
            if state.outstanding.remove(&seq).is_none() {
                return Err(SpendError::Corrupt);
            }
        }
    }
    Ok(())
}

/// Replace the journal by the lines of other memberships and one `base` of this one. Nothing is
/// outstanding when this runs (recovery settled it all).
fn compact(state: &mut State, membership: &str, text: &[u8]) -> Result<(), SpendError> {
    let mut out = Vec::new();
    for line in text
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let record: Record = serde_json::from_slice(line).map_err(|_| SpendError::Corrupt)?;
        if record.membership() != membership {
            out.extend_from_slice(line);
            out.push(b'\n');
        }
    }
    let base = Record::Base {
        m: membership.to_owned(),
        next_seq: state.next_seq,
        tokens: state.tokens,
        cost: state.cost,
        cost_unknown: state.cost_unknown,
        settles: state.settles,
        published: state.published,
    };
    out.extend(serde_json::to_vec(&base).map_err(|_| SpendError::Journal)?);
    out.push(b'\n');
    let temp = state.path.with_extension("jsonl.tmp");
    let _ = std::fs::remove_file(&temp);
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp)
            .map_err(journal_error)?;
        file.write_all(&out).map_err(journal_error)?;
        file.sync_all().map_err(journal_error)?;
    }
    std::fs::rename(&temp, &state.path).map_err(journal_error)?;
    if let Some(dir) = state.path.parent() {
        File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(journal_error)?;
    }
    state.journal = open_append(&state.path)?;
    state.len = out.len() as u64;
    Ok(())
}

/// One operation's reserved worst case. Settled exactly once: by [`Self::settle`], or, when
/// dropped unsettled, as unknown usage (the whole reservation is charged).
#[must_use = "an unsettled reservation is charged in full when dropped"]
pub struct RoomReservation {
    account: Arc<RoomAccount>,
    seq: u64,
    tokens: u64,
    cost: Option<u64>,
    price: Option<PricingConfig>,
    done: bool,
}

impl RoomReservation {
    /// Replace the reservation with what the operation measured (`Some`), or charge the whole
    /// reservation when its usage is not established (`None`).
    ///
    /// # Errors
    ///
    /// The settlement could not be journalled. The reservation then stays outstanding in
    /// full: no headroom is freed, and the next start charges it.
    pub fn settle(mut self, measured: Option<&TokenUsage>) -> Result<(), SpendError> {
        self.done = true;
        self.account.settle_op(
            self.seq,
            (self.tokens, self.cost),
            self.price.as_ref(),
            measured,
        )
    }
}

impl RoomReservation {
    /// Give the reservation back: nothing was sent, so nothing is spent. Only for a request
    /// that was refused before any endpoint could see it.
    ///
    /// # Errors
    ///
    /// The release could not be journalled: the reservation stays outstanding in full, and the
    /// next start charges it.
    pub fn release(mut self) -> Result<(), SpendError> {
        self.done = true;
        self.account.release_op(self.seq)
    }
}

impl Drop for RoomReservation {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.account.settle_op(
                self.seq,
                (self.tokens, self.cost),
                self.price.as_ref(),
                None,
            );
        }
    }
}
