//! Story 23.7 (AC7): the runner-wide bound on live child attempts.
//!
//! One [`LiveChildLimiter`] is owned by the runner, so the direct subagent
//! capability, flat waves and nested waves all admit through the same two
//! counters: attempts live across the whole runtime, and attempts live under
//! one immediate parent. A coordinator occupies a slot exactly like a leaf for
//! as long as it lives, but takes no execution permit from the supervisor, so
//! a coordinator waiting for its children never holds the last execution slot.
//!
//! Admission is a pure check-and-increment under one lock, taken before the
//! launch allocates a worktree, charges a provider or starts a tool. The
//! returned [`LiveChildPermit`] frees both counters exactly once, whichever
//! way the attempt ends (refusal after admission, cancel, failure, panic).

use std::collections::HashMap;
use std::sync::Arc;

/// Runtime-wide default for live attempts (coordinators included).
pub const DEFAULT_GLOBAL_LIVE_CHILDREN: usize = 8;
/// Default for live attempts under one immediate parent.
pub const DEFAULT_PARENT_LIVE_CHILDREN: usize = 8;

/// Which bound refused a launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanOutScope {
    /// The runtime-wide live-attempt bound.
    Global,
    /// The bound on live attempts under one immediate parent.
    Parent,
}

impl FanOutScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::Global => "runtime-wide",
            Self::Parent => "per-parent",
        }
    }
}

/// A refused admission: which cap, and its value. Carries no content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FanOutRefusal {
    pub scope: FanOutScope,
    pub limit: usize,
}

#[derive(Default)]
struct Counts {
    live: usize,
    by_parent: HashMap<String, usize>,
}

/// The wake an idle waiter sleeps on.
#[derive(Default)]
struct IdleWake(tokio::sync::Notify);

type CountsGuard<'a> = std::sync::MutexGuard<'a, Counts>; // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: guard of `counts`, never held across an await. Story 23.7 AC7.

/// Shared live-attempt counters. Cheap to share through an `Arc`.
pub struct LiveChildLimiter {
    global: usize,
    per_parent: usize,
    counts: std::sync::Mutex<Counts>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: check-and-increment never awaits and the permit's Drop releases synchronously. Story 23.7 AC7.
    idle: IdleWake,
}

impl LiveChildLimiter {
    pub fn new(global: usize, per_parent: usize) -> Arc<Self> {
        Arc::new(Self {
            global,
            per_parent,
            counts: Default::default(),
            idle: IdleWake::default(),
        })
    }

    /// Resolve once no attempt holds a slot (Story 26.11: a stop joins what it cancelled).
    pub async fn idle(&self) {
        loop {
            let woken = self.idle.0.notified();
            tokio::pin!(woken);
            // Register before the check, so a release between them is not lost.
            woken.as_mut().enable();
            if self.live() == 0 {
                return;
            }
            woken.await;
        }
    }

    /// Reserve one global and one per-parent slot, or refuse. Zero denies.
    pub fn try_acquire(self: &Arc<Self>, parent: &str) -> Result<LiveChildPermit, FanOutRefusal> {
        let mut counts = self.lock();
        if counts.live >= self.global {
            return Err(FanOutRefusal {
                scope: FanOutScope::Global,
                limit: self.global,
            });
        }
        let under_parent = counts.by_parent.get(parent).copied().unwrap_or(0);
        if under_parent >= self.per_parent {
            return Err(FanOutRefusal {
                scope: FanOutScope::Parent,
                limit: self.per_parent,
            });
        }
        counts.live += 1;
        counts
            .by_parent
            .insert(parent.to_string(), under_parent + 1);
        Ok(LiveChildPermit {
            limiter: Arc::clone(self),
            parent: parent.to_string(),
        })
    }

    /// Attempts currently holding a slot (observability and tests).
    pub fn live(&self) -> usize {
        self.lock().live
    }

    fn lock(&self) -> CountsGuard<'_> {
        // A poisoned lock still holds consistent counters: every critical
        // section is a single check-and-update.
        self.counts.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn release(&self, parent: &str) {
        let mut counts = self.lock();
        counts.live = counts.live.saturating_sub(1);
        if let Some(under_parent) = counts.by_parent.get_mut(parent) {
            *under_parent = under_parent.saturating_sub(1);
            if *under_parent == 0 {
                counts.by_parent.remove(parent);
            }
        }
        if counts.live == 0 {
            self.idle.0.notify_waiters();
        }
    }
}

/// One live attempt's slot; dropping it releases both counters once.
#[must_use = "dropping the permit releases the live-child slot"]
pub struct LiveChildPermit {
    limiter: Arc<LiveChildLimiter>,
    parent: String,
}

impl Drop for LiveChildPermit {
    fn drop(&mut self) {
        self.limiter.release(&self.parent);
    }
}

impl std::fmt::Debug for LiveChildPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveChildPermit").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_cap_admits_and_one_over_is_refused_with_the_scope() {
        let limiter = LiveChildLimiter::new(3, 2);
        let a = limiter.try_acquire("p1").unwrap();
        let _b = limiter.try_acquire("p1").unwrap();
        let refused = limiter.try_acquire("p1").unwrap_err();
        assert_eq!(
            refused,
            FanOutRefusal {
                scope: FanOutScope::Parent,
                limit: 2
            }
        );
        let _c = limiter.try_acquire("p2").unwrap();
        let refused = limiter.try_acquire("p3").unwrap_err();
        assert_eq!(
            refused,
            FanOutRefusal {
                scope: FanOutScope::Global,
                limit: 3
            }
        );
        assert_eq!(limiter.live(), 3);
        drop(a);
        assert_eq!(limiter.live(), 2);
        assert!(limiter.try_acquire("p3").is_ok());
    }

    #[test]
    fn zero_denies_and_release_is_exactly_once() {
        let limiter = LiveChildLimiter::new(0, 8);
        assert_eq!(
            limiter.try_acquire("p").unwrap_err().scope,
            FanOutScope::Global
        );
        let limiter = LiveChildLimiter::new(8, 0);
        assert_eq!(
            limiter.try_acquire("p").unwrap_err().scope,
            FanOutScope::Parent
        );
        let limiter = LiveChildLimiter::new(1, 1);
        let permit = limiter.try_acquire("p").unwrap();
        drop(permit);
        drop(limiter.try_acquire("p").unwrap());
        assert_eq!(limiter.live(), 0);
    }

    #[test]
    fn concurrent_racers_never_exceed_the_global_cap() {
        let limiter = LiveChildLimiter::new(4, 16);
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let threads: Vec<_> = (0..16)
            .map(|i| {
                let limiter = Arc::clone(&limiter);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    limiter.try_acquire(&format!("p{i}"))
                })
            })
            .collect();
        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 4);
        assert_eq!(limiter.live(), 4);
    }
}
