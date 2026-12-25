//! Story 27.2: what an owned background child is funded with, and how its
//! spend is reported.
//!
//! The funding belongs to the *logical* child, not to one attempt: a later
//! attempt (a follow-up, a successor) reuses the same [`ChildSpend`], deadline
//! and lineage, so its spend continues the same total and nothing is topped up.

use std::fmt;
use std::sync::Arc;

use crate::domain::models::AgentId;
use crate::domain::models::owned_work::LineageSet;
use crate::infrastructure::subagent::ChildSpend;
use crate::infrastructure::subagent::park_slot::ParkSlot;
use crate::infrastructure::subagent::protected_ids::ProtectedNamespace;

/// One logical child's allowance, original deadline and work lineage.
#[derive(Clone)]
pub struct OwnedFunding {
    pub spend: Arc<ChildSpend>,
    pub deadline: Option<tokio::time::Instant>,
    pub lineage: LineageSet,
}

/// What a counted launch carries to the runner as its context attachment.
pub struct OwnedLaunch {
    pub funding: OwnedFunding,
    pub namespace: ProtectedNamespace,
    /// Where a follow-up may claim this child while the operator has it parked. A launch
    /// with none is a child nothing can claim.
    pub park: Option<Arc<ParkSlot>>,
}

impl OwnedLaunch {
    #[must_use]
    pub fn new(funding: OwnedFunding, namespace: ProtectedNamespace) -> Self {
        Self {
            funding,
            namespace,
            park: None,
        }
    }

    #[must_use]
    pub fn parkable(mut self, park: Arc<ParkSlot>) -> Self {
        self.park = Some(park);
        self
    }
}

/// Whether a reported figure was read from provider usage or is a reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FigureBasis {
    /// Every settled operation was measured and nothing is in flight.
    Measured,
    /// The figure includes a whole reservation: an operation whose usage was not
    /// established, or one still in flight.
    Reserved,
}

impl FigureBasis {
    fn label(self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::Reserved => "reserved",
        }
    }
}

/// One allowance dimension: what was spent against what is allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpendFigure {
    pub unit: &'static str,
    pub spent: u64,
    pub limit: u64,
    pub basis: FigureBasis,
}

impl fmt::Display for SpendFigure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} of {} {} ({})",
            self.spent,
            self.limit,
            self.unit,
            self.basis.label()
        )
    }
}

/// The task and result surface's account of one child's spend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpendSummary {
    /// The logical child: the first attempt that used this funding.
    pub child: String,
    /// The attempt being reported.
    pub attempt: String,
    pub tokens: Option<SpendFigure>,
    pub cost: Option<SpendFigure>,
}

impl fmt::Display for SpendSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "child {}, attempt {}", self.child, self.attempt)?;
        for figure in [&self.tokens, &self.cost].into_iter().flatten() {
            write!(f, "; {figure}")?;
        }
        Ok(())
    }
}

impl OwnedFunding {
    /// The spend of the child so far, as of `attempt`. The figure counts what is
    /// settled plus what is held for operations in flight; it is `Measured` only
    /// when nothing in it is a reservation.
    pub fn summary(&self, attempt: &AgentId) -> SpendSummary {
        let snapshot = self.spend.snapshot();
        let basis = |reserved: u64| {
            if reserved == 0 && snapshot.unmeasured_operations == 0 {
                FigureBasis::Measured
            } else {
                FigureBasis::Reserved
            }
        };
        let spent = |used: u64, held: u64| used.saturating_add(held);
        SpendSummary {
            child: snapshot
                .first_attempt
                .clone()
                .unwrap_or_else(|| attempt.as_str().to_owned()),
            attempt: attempt.as_str().to_owned(),
            tokens: snapshot.token_limit.map(|limit| SpendFigure {
                unit: "tokens",
                spent: spent(snapshot.used_tokens, snapshot.reserved_tokens),
                limit,
                basis: basis(snapshot.reserved_tokens),
            }),
            cost: snapshot.cost_limit.map(|limit| SpendFigure {
                unit: "micro-USD",
                spent: spent(snapshot.used_cost, snapshot.reserved_cost),
                limit,
                basis: basis(snapshot.reserved_cost),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::TokenUsage;
    use crate::infrastructure::subagent::ChildBudgetPolicy;
    use std::collections::HashMap;

    fn funding(tokens: u64) -> OwnedFunding {
        let policy = ChildBudgetPolicy::new(Some(tokens), None, HashMap::new())
            .expect("a dimension is configured");
        OwnedFunding {
            spend: ChildSpend::new(&policy, None),
            deadline: None,
            lineage: LineageSet::seed(1),
        }
    }

    fn usage(tokens_in: u32, tokens_out: u32) -> TokenUsage {
        TokenUsage {
            tokens_in,
            tokens_out,
            parent_ctx: 0,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reasoning_tokens: None,
        }
    }

    #[test]
    fn a_measured_operation_reports_measured_units_against_the_limit() {
        let funding = funding(100);
        let first = AgentId::new();
        funding.spend.note_attempt(first.as_str());
        funding
            .spend
            .reserve("p", "m", 40, 10)
            .expect("fits")
            .settle(Some(&usage(30, 5)));
        let summary = funding.summary(&first);
        assert_eq!(summary.child, first.as_str());
        assert_eq!(summary.attempt, first.as_str());
        assert_eq!(
            summary.tokens,
            Some(SpendFigure {
                unit: "tokens",
                spent: 35,
                limit: 100,
                basis: FigureBasis::Measured
            })
        );
        assert_eq!(summary.cost, None, "no cost allowance is configured");
    }

    #[test]
    fn an_unmeasured_or_in_flight_operation_reports_a_reserved_figure() {
        let funding = funding(100);
        let attempt = AgentId::new();
        funding.spend.note_attempt(attempt.as_str());
        funding
            .spend
            .reserve("p", "m", 30, 10)
            .expect("fits")
            .settle(None);
        let unknown = funding.summary(&attempt).tokens.expect("token figure");
        assert_eq!((unknown.spent, unknown.basis), (40, FigureBasis::Reserved));

        let held = funding.spend.reserve("p", "m", 10, 0).expect("fits");
        let in_flight = funding.summary(&attempt).tokens.expect("token figure");
        assert_eq!(in_flight.spent, 50);
        drop(held);
    }

    #[test]
    fn a_later_attempt_continues_the_same_total_under_the_first_childs_name() {
        let funding = funding(100);
        let (first, second) = (AgentId::new(), AgentId::new());
        funding.spend.note_attempt(first.as_str());
        funding
            .spend
            .reserve("p", "m", 40, 0)
            .expect("fits")
            .settle(Some(&usage(40, 0)));
        let reused = funding.clone();
        reused.spend.note_attempt(second.as_str());
        reused
            .spend
            .reserve("p", "m", 60, 0)
            .expect("exactly the rest fits")
            .settle(Some(&usage(60, 0)));
        let summary = reused.summary(&second);
        assert_eq!(summary.child, first.as_str());
        assert_eq!(summary.attempt, second.as_str());
        assert_eq!(summary.tokens.map(|figure| figure.spent), Some(100));
        assert!(
            funding.spend.reserve("p", "m", 1, 0).is_err(),
            "the first handle sees the same spent total"
        );
    }
}
