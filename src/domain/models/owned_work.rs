//! Story 27.2: the finite count of child launches a delegation lineage may start.
//!
//! One operator-initiated delegation seeds a counter. Every group, continuation
//! and descendant of that delegation shares it, so a result cannot renew its
//! own authority to start more work. A launch takes its units *before* its
//! effect; only a proved pre-effect refusal gives one back.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static NEXT_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
struct Counter {
    /// Total order for lock acquisition; also the counter's identity.
    id: u64,
    limit: u32,
    remaining: parking_lot::Mutex<u32>,
    /// Set once work of this lineage was launched from a turn that held material the operator
    /// did not write. It never clears, and every set that shares this counter sees it.
    restricted: AtomicBool,
}

/// A cloneable set of shared work counters. Clones share the same counters.
#[derive(Debug, Clone)]
pub struct LineageSet {
    /// Sorted by `id`, each counter once.
    counters: Arc<[Arc<Counter>]>,
}

impl LineageSet {
    /// A new lineage with its own counter holding `limit` units.
    pub fn seed(limit: u32) -> Self {
        let counter = Arc::new(Counter {
            id: NEXT_COUNTER.fetch_add(1, Ordering::Relaxed),
            limit,
            remaining: parking_lot::Mutex::new(limit),
            restricted: AtomicBool::new(false),
        });
        Self {
            counters: Arc::from(vec![counter]),
        }
    }

    /// Both sets' counters, each kept once: a counter present in both is charged
    /// once per reservation, never twice.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        let mut merged: Vec<Arc<Counter>> = self
            .counters
            .iter()
            .chain(other.counters.iter())
            .cloned()
            .collect();
        merged.sort_by_key(|counter| counter.id);
        merged.dedup_by_key(|counter| counter.id);
        Self {
            counters: Arc::from(merged),
        }
    }

    /// Take `n` units from every counter, or none. Concurrent reservations are
    /// serialised by locking the counters in id order, so none can overspend and
    /// none is refused because another is only passing through. One permit per
    /// unit is returned.
    pub fn reserve(&self, n: usize) -> Result<Vec<WorkPermit>, OwnedRefusal> {
        let units = u32::try_from(n).map_err(|_| OwnedRefusal::Lineage)?;
        let mut guards: Vec<_> = self
            .counters
            .iter()
            .map(|counter| counter.remaining.lock())
            .collect();
        if guards.iter().any(|remaining| **remaining < units) {
            return Err(OwnedRefusal::Lineage);
        }
        for remaining in &mut guards {
            **remaining -= units;
        }
        drop(guards);
        Ok((0..n)
            .map(|_| WorkPermit {
                counters: self.counters.clone(),
            })
            .collect())
    }

    /// Record that a turn holding foreign material started work of this lineage. Its results
    /// are then no longer the operator's own, for this lineage and everything that descends from
    /// it.
    pub fn mark_restricted(&self) {
        for counter in self.counters.iter() {
            counter.restricted.store(true, Ordering::Release);
        }
    }

    /// Whether any counter of the set was marked by [`Self::mark_restricted`].
    #[must_use]
    pub fn is_restricted(&self) -> bool {
        self.counters
            .iter()
            .any(|counter| counter.restricted.load(Ordering::Acquire))
    }

    /// The fewest units left on any counter of the set.
    pub fn remaining(&self) -> u32 {
        self.counters
            .iter()
            .map(|counter| *counter.remaining.lock())
            .min()
            .unwrap_or(0)
    }
}

/// One reserved unit of work on every counter of a lineage. Not cloneable.
/// Dropping it keeps the debit: only [`WorkPermit::refund_pre_effect`] returns it.
#[derive(Debug)]
#[must_use = "a permit is committed once the work has an effect, or refunded when it provably had none"]
pub struct WorkPermit {
    counters: Arc<[Arc<Counter>]>,
}

impl WorkPermit {
    /// The work took effect (or may have): the debit stays.
    pub fn commit(self) {}

    /// The work provably had no effect: return the unit to every counter.
    pub fn refund_pre_effect(self) {
        for counter in self.counters.iter() {
            let mut remaining = counter.remaining.lock();
            *remaining = remaining.saturating_add(1).min(counter.limit);
        }
    }
}

/// Why an owned launch, continuation or wake was refused before any effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnedRefusal {
    /// The caller's grant or restrictions do not allow it.
    Authority,
    /// This host or process cannot run owned background work.
    Host,
    /// The parent's or the child's route cannot be accepted, metered or priced.
    Route,
    /// No positive, enforceable token or cost allowance, or it is spent.
    Allowance,
    /// No room: batch size, wake or pending capacity.
    Capacity,
    /// The delegation lineage has no work units left.
    Lineage,
    /// The session, deadline or incarnation it belongs to is gone.
    Stale,
}

impl fmt::Display for OwnedRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Authority => "the call's authority does not allow background work",
            Self::Host => "this host cannot run owned background work",
            Self::Route => "the route cannot be accepted, metered or priced for background work",
            Self::Allowance => "there is no positive, enforceable child allowance left",
            Self::Capacity => "there is no capacity for this much background work",
            Self::Lineage => "this delegation has no background work left",
            Self::Stale => "the session, deadline or incarnation of this work has ended",
        })
    }
}

impl std::error::Error for OwnedRefusal {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_takes_every_unit_or_none() {
        let set = LineageSet::seed(3);
        let permits = set.reserve(2).expect("two of three");
        assert_eq!(permits.len(), 2);
        assert_eq!(set.remaining(), 1);
        assert_eq!(set.reserve(2).err(), Some(OwnedRefusal::Lineage));
        assert_eq!(set.remaining(), 1, "a refused reservation takes nothing");
        set.reserve(1)
            .expect("the last unit")
            .into_iter()
            .for_each(WorkPermit::commit);
        assert_eq!(set.reserve(1).err(), Some(OwnedRefusal::Lineage));
    }

    #[test]
    fn commit_and_drop_keep_the_debit_and_refund_returns_it() {
        let set = LineageSet::seed(3);
        let mut permits = set.reserve(3).expect("all three");
        permits.pop().expect("permit").commit();
        drop(permits.pop().expect("permit"));
        assert_eq!(set.remaining(), 0, "commit and drop keep the debit");
        permits.pop().expect("permit").refund_pre_effect();
        assert_eq!(set.remaining(), 1, "only the refund returns a unit");
        set.reserve(1).expect("the refunded unit is usable again");
    }

    #[test]
    fn a_refund_never_exceeds_the_seed() {
        let set = LineageSet::seed(1);
        let permit = set.reserve(1).expect("one").pop().expect("permit");
        permit.refund_pre_effect();
        assert_eq!(set.remaining(), 1);
    }

    #[test]
    fn union_with_itself_charges_each_counter_once() {
        let set = LineageSet::seed(2);
        let twice = set.union(&set.clone());
        twice.reserve(1).expect("one unit");
        assert_eq!(set.remaining(), 1, "charged once, not twice");
        twice.reserve(1).expect("the second unit");
        assert_eq!(twice.reserve(1).err(), Some(OwnedRefusal::Lineage));
    }

    #[test]
    fn a_union_is_refused_when_any_counter_is_short_and_charges_none() {
        let rich = LineageSet::seed(5);
        let poor = LineageSet::seed(1);
        let both = rich.union(&poor);
        assert_eq!(both.reserve(2).err(), Some(OwnedRefusal::Lineage));
        assert_eq!(
            rich.remaining(),
            5,
            "the counter that could pay was not charged"
        );
        assert_eq!(poor.remaining(), 1);
    }

    #[test]
    fn a_restricted_mark_follows_every_set_that_shares_a_counter() {
        let root = LineageSet::seed(3);
        let child = root.union(&LineageSet::seed(1));
        assert!(!root.is_restricted() && !child.is_restricted());
        child.mark_restricted();
        assert!(root.is_restricted(), "the root shares the marked counter");
        assert!(
            !LineageSet::seed(3).is_restricted(),
            "a new delegation starts clean"
        );
    }

    #[test]
    fn racing_the_last_units_of_overlapping_lineages_never_overspends() {
        use std::sync::{Barrier, atomic::AtomicU32};

        let (a, shared, b) = (
            LineageSet::seed(7),
            LineageSet::seed(10),
            LineageSet::seed(7),
        );
        let left = a.union(&shared);
        let right = shared.union(&b);
        let barrier = Arc::new(Barrier::new(32));
        let granted_left = Arc::new(AtomicU32::new(0));
        let granted_right = Arc::new(AtomicU32::new(0));
        let threads: Vec<_> = (0..32)
            .map(|index| {
                let (barrier, set, granted) = if index % 2 == 0 {
                    (barrier.clone(), left.clone(), granted_left.clone())
                } else {
                    (barrier.clone(), right.clone(), granted_right.clone())
                };
                std::thread::spawn(move || {
                    barrier.wait();
                    while let Ok(permits) = set.reserve(1) {
                        granted.fetch_add(1, Ordering::SeqCst);
                        permits.into_iter().for_each(WorkPermit::commit);
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("racing thread");
        }
        let (l, r) = (
            granted_left.load(Ordering::SeqCst),
            granted_right.load(Ordering::SeqCst),
        );
        assert_eq!(a.remaining() + l, 7, "left-only counter");
        assert_eq!(b.remaining() + r, 7, "right-only counter");
        assert_eq!(shared.remaining() + l + r, 10, "the shared counter");
        assert!(l + r <= 10);
        assert!(
            shared.remaining() == 0 || a.remaining() == 0 || b.remaining() == 0,
            "the race ended only when a counter was exhausted"
        );
    }
}
