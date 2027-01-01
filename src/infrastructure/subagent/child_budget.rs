//! Story 23.7 (AC5): a child's token and cost allowance, settled per operation.
//!
//! The operator configures one finite allowance per delegated child
//! (`[subagents].child_token_limit`, `child_cost_limit_micros`). Before every
//! provider request a child *reserves* a bounded worst case for the route that
//! will actually serve it (input ceiling plus the request's output maximum,
//! priced at the route's highest applicable rate); the request is only sent
//! when the reservation fits. At equality the last fitting operation is
//! allowed; the next one that does not fit sends nothing.
//!
//! The reservation is settled against what the operation measured. An
//! operation whose usage was not established (an abandoned stream, a missing
//! counter, a failed open, a dropped attempt) is charged its whole reservation:
//! unknown usage never frees budget. Nothing here claims the remote service
//! refunded anything.

use std::collections::HashMap;
use std::sync::Arc;

use crate::domain::models::pricing::PricingConfig;
use crate::domain::models::subagent_view::{
    ChildUsage, CostReading, EffectiveLimits, InconclusiveCharge, MeasuredUsage,
};
use crate::domain::models::usage::TokenUsage;

/// The operator's per-child allowance and the price table that converts tokens
/// to cost. Built once at startup; unset dimensions stay unlimited.
#[derive(Clone)]
pub struct ChildBudgetPolicy {
    tokens: Option<u64>,
    cost_micros: Option<u64>,
    pricing: Arc<HashMap<String, PricingConfig>>,
    /// Story 26.11: the host's daily spend cap, when a child's attempts are reserved against it.
    daily: Option<Arc<super::DailyFunding>>,
}

impl ChildBudgetPolicy {
    /// `None` when no dimension is configured: nothing is enforced.
    pub fn new(
        tokens: Option<u64>,
        cost_micros: Option<u64>,
        pricing: HashMap<String, PricingConfig>,
    ) -> Option<Self> {
        (tokens.is_some() || cost_micros.is_some()).then(|| Self {
            tokens,
            cost_micros,
            pricing: Arc::new(pricing),
            daily: None,
        })
    }

    /// Story 26.11: also reserve every attempt of a child against the daily spend cap.
    #[must_use]
    pub fn with_daily(mut self, daily: Option<Arc<super::DailyFunding>>) -> Self {
        self.daily = daily;
        self
    }

    /// Story 26.11: a policy that enforces nothing but measures every attempt, so a child with
    /// no allowance still shows its measured spend. No allowance is not no measurement.
    pub fn measure_only(pricing: HashMap<String, PricingConfig>) -> Self {
        Self {
            tokens: None,
            cost_micros: None,
            pricing: Arc::new(pricing),
            daily: None,
        }
    }

    /// The configured token allowance, when there is one.
    pub fn tokens(&self) -> Option<u64> {
        self.tokens
    }

    /// The configured cost allowance in micro-dollars, when there is one.
    pub fn cost_micros(&self) -> Option<u64> {
        self.cost_micros
    }

    /// Whether `provider_id`/`model` has a usable price: the condition under
    /// which a cost allowance can be reserved against that route.
    pub fn prices(&self, provider_id: &str, model: &str) -> bool {
        lookup(&self.pricing, provider_id, model)
            .is_some_and(|rate| worst_case_micros(rate, 0, 0).is_some())
    }
}

/// Which allowance refused an operation, and its configured value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetStop {
    pub dimension: &'static str,
    pub limit: u64,
}

#[derive(Default)]
struct Account {
    token_limit: Option<u64>,
    cost_limit: Option<u64>,
    used_tokens: u64,
    used_cost: u64,
    reserved_tokens: u64,
    reserved_cost: u64,
    /// Operations charged their whole reservation because usage was not established.
    unmeasured_operations: u32,
    /// The first attempt that used this allowance: the logical child's name.
    first_attempt: Option<String>,
    /// What THIS child's own operations measured (never a descendant's, never a reservation):
    /// the roster's figures (Story 26.5). `used_*` above stay the enforcement totals, which
    /// include descendants and inconclusive charges.
    own: Attribution,
}

/// The roster's view of one child's own operations, kept apart from the enforcement totals.
#[derive(Default)]
struct Attribution {
    /// Operations whose usage was established.
    measured_operations: u32,
    measured_tokens: u64,
    /// Micro-dollars of the measured operations that had a usable price, and how many did.
    priced_operations: u32,
    priced_micros: u64,
    /// Operations charged their whole reservation because usage was not established.
    inconclusive_operations: u32,
    inconclusive_tokens: u64,
    /// Micro-dollars charged without a measurement: whole reservations, and the reserved cost
    /// of a measured operation whose price could not be applied.
    inconclusive_micros: u64,
}

/// How one operation settled on the child that issued it.
#[derive(Clone, Copy)]
enum Settled {
    /// Released with nothing used (a refused request that held other allowances).
    Released,
    /// Usage was established; `priced` says whether a usable price turned it into cost.
    Measured { priced: bool },
    /// Usage was not established: the whole reservation was charged.
    Inconclusive,
}

/// A point-in-time reading of one allowance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpendSnapshot {
    pub token_limit: Option<u64>,
    pub cost_limit: Option<u64>,
    /// Settled tokens and micro-dollars.
    pub used_tokens: u64,
    pub used_cost: u64,
    /// Held for operations still in flight.
    pub reserved_tokens: u64,
    pub reserved_cost: u64,
    /// Settled operations whose usage was not established and were charged in full.
    pub unmeasured_operations: u32,
    /// The first attempt that used this allowance.
    pub first_attempt: Option<String>,
}

impl Account {
    fn tokens_left(&self) -> Option<u64> {
        self.token_limit.map(|limit| {
            limit.saturating_sub(self.used_tokens.saturating_add(self.reserved_tokens))
        })
    }

    fn cost_left(&self) -> Option<u64> {
        self.cost_limit
            .map(|limit| limit.saturating_sub(self.used_cost.saturating_add(self.reserved_cost)))
    }
}

type Guarded = parking_lot::Mutex<Account>; // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: check-and-update only, never held across an await. Story 23.7 AC5.

/// One child's allowance. Everything the child spends is also debited from each
/// ancestor allowance (`parent`), so a delegating child cannot hide spend in its
/// descendants.
pub struct ChildSpend {
    account: Guarded,
    pricing: Arc<HashMap<String, PricingConfig>>,
    daily: Option<Arc<super::DailyFunding>>,
    parent: Option<Arc<ChildSpend>>,
}

fn lowest(own: Option<u64>, inherited: Option<u64>) -> Option<u64> {
    match (own, inherited) {
        (Some(own), Some(inherited)) => Some(own.min(inherited)),
        (own, inherited) => own.or(inherited),
    }
}

impl ChildSpend {
    /// A child's allowance: the policy's, never more than what its immediate
    /// parent has left (a nested child cannot outspend its parent's remainder).
    pub fn new(policy: &ChildBudgetPolicy, parent: Option<Arc<ChildSpend>>) -> Arc<Self> {
        let (parent_tokens, parent_cost) = parent.as_ref().map_or((None, None), |parent| {
            let account = parent.account.lock();
            (account.tokens_left(), account.cost_left())
        });
        Arc::new(Self {
            account: Guarded::new(Account {
                token_limit: lowest(policy.tokens, parent_tokens),
                cost_limit: lowest(policy.cost_micros, parent_cost),
                ..Account::default()
            }),
            pricing: policy.pricing.clone(),
            daily: policy.daily.clone(),
            parent,
        })
    }

    /// The daily spend cap this child's attempts are reserved against, when the host has one.
    pub fn daily(&self) -> Option<&Arc<super::DailyFunding>> {
        self.daily.as_ref()
    }

    /// This allowance and every ancestor's, nearest first.
    fn chain(self: &Arc<Self>) -> Vec<Arc<ChildSpend>> {
        let mut chain = vec![self.clone()];
        while let Some(parent) = chain.last().and_then(|node| node.parent.clone()) {
            chain.push(parent);
        }
        chain
    }

    /// Reserve on THIS allowance only, or refuse with nothing reserved.
    fn try_reserve(&self, tokens: u64, cost: u64) -> Result<(), BudgetStop> {
        let mut account = self.account.lock();
        if let Some(limit) = account.token_limit
            && account
                .used_tokens
                .saturating_add(account.reserved_tokens)
                .checked_add(tokens)
                .is_none_or(|total| total > limit)
        {
            return Err(BudgetStop {
                dimension: "token",
                limit,
            });
        }
        if let Some(limit) = account.cost_limit
            && account
                .used_cost
                .saturating_add(account.reserved_cost)
                .checked_add(cost)
                .is_none_or(|total| total > limit)
        {
            return Err(BudgetStop {
                dimension: "cost",
                limit,
            });
        }
        account.reserved_tokens = account.reserved_tokens.saturating_add(tokens);
        account.reserved_cost = account.reserved_cost.saturating_add(cost);
        Ok(())
    }

    /// Replace a reservation on THIS allowance with what was charged. `own` is true only on the
    /// child that issued the operation: ancestors are debited but never credited with
    /// attribution, so a parent's own figures never include its children's.
    fn settle_here(&self, reserved: (u64, u64), charged: (u64, u64), settled: Settled, own: bool) {
        let mut account = self.account.lock();
        account.reserved_tokens = account.reserved_tokens.saturating_sub(reserved.0);
        account.reserved_cost = account.reserved_cost.saturating_sub(reserved.1);
        account.used_tokens = account.used_tokens.saturating_add(charged.0);
        account.used_cost = account.used_cost.saturating_add(charged.1);
        if matches!(settled, Settled::Inconclusive) {
            account.unmeasured_operations = account.unmeasured_operations.saturating_add(1);
        }
        if !own {
            return;
        }
        let own = &mut account.own;
        match settled {
            Settled::Released => {}
            Settled::Measured { priced } => {
                own.measured_operations = own.measured_operations.saturating_add(1);
                own.measured_tokens = own.measured_tokens.saturating_add(charged.0);
                if priced {
                    own.priced_operations = own.priced_operations.saturating_add(1);
                    own.priced_micros = own.priced_micros.saturating_add(charged.1);
                } else {
                    own.inconclusive_micros = own.inconclusive_micros.saturating_add(charged.1);
                }
            }
            Settled::Inconclusive => {
                own.inconclusive_operations = own.inconclusive_operations.saturating_add(1);
                own.inconclusive_tokens = own.inconclusive_tokens.saturating_add(charged.0);
                own.inconclusive_micros = own.inconclusive_micros.saturating_add(charged.1);
            }
        }
    }

    /// Reserve the worst case of ONE operation on the serving route
    /// (`provider_id`, `model`): at most `input_ceiling` prompt tokens and
    /// `max_output` completion tokens. Refuses, with nothing reserved, when
    /// either allowance cannot cover it or a priced allowance has no price.
    pub fn reserve(
        self: &Arc<Self>,
        provider_id: &str,
        model: &str,
        input_ceiling: u64,
        max_output: u64,
    ) -> Result<Reservation, BudgetStop> {
        let tokens = input_ceiling.saturating_add(max_output);
        let cost_limit = self.account.lock().cost_limit;
        let (price, cost) = if let Some(limit) = cost_limit {
            let unpriced = BudgetStop {
                dimension: "cost (the serving route has no usable price)",
                limit,
            };
            let rate = lookup(&self.pricing, provider_id, model).ok_or(unpriced)?;
            let cost = worst_case_micros(rate, input_ceiling, max_output).ok_or(unpriced)?;
            (Some(rate.clone()), cost)
        } else {
            // No cost cap: nothing is reserved, but a usable price still turns what the
            // operation measures into cost. A route without one stays unpriced, never free.
            let price = lookup(&self.pricing, provider_id, model)
                .filter(|rate| worst_case_micros(rate, 0, 0).is_some())
                .cloned();
            (price, 0)
        };
        // The same worst case is reserved on every allowance up the chain; one
        // that cannot cover it refuses the request and releases the others.
        let mut held: Vec<Arc<ChildSpend>> = Vec::new();
        for node in self.chain() {
            match node.try_reserve(tokens, cost) {
                Ok(()) => held.push(node),
                Err(stop) => {
                    for done in held {
                        done.settle_here((tokens, cost), (0, 0), Settled::Released, false);
                    }
                    return Err(stop);
                }
            }
        }
        Ok(Reservation {
            chain: held,
            tokens,
            cost,
            price,
        })
    }

    /// What is left of each allowance (tests and diagnostics).
    pub fn remaining(&self) -> (Option<u64>, Option<u64>) {
        let account = self.account.lock();
        (account.tokens_left(), account.cost_left())
    }

    /// Name the attempt that is about to use this allowance. Only the first
    /// attempt is kept: it names the logical child across later attempts.
    pub fn note_attempt(&self, attempt: &str) {
        self.account
            .lock()
            .first_attempt
            .get_or_insert_with(|| attempt.to_owned());
    }

    /// What the roster may say about this child's own work (Story 26.5). Measured figures
    /// count only settled operations whose usage was established: a reservation held for an
    /// operation in flight is not spend. An operation charged its whole reservation without a
    /// measurement is reported apart, as a charge. Descendants' spend is not included (it is
    /// debited from this allowance too, but belongs to their rows), so summing a roster never
    /// counts a nested child twice. The limits are the effective ones, with their units.
    ///
    /// An owned child's allowance outlives its attempts, so for it these are the logical
    /// child's figures across attempts.
    pub fn roster_usage(&self) -> ChildUsage {
        let account = self.account.lock();
        let own = &account.own;
        let cost = if own.measured_operations == 0 {
            CostReading::None
        } else if own.priced_operations == 0 {
            CostReading::Unpriced
        } else if own.priced_operations == own.measured_operations {
            CostReading::Known {
                micros: own.priced_micros,
            }
        } else {
            CostReading::AtLeast {
                micros: own.priced_micros,
            }
        };
        ChildUsage {
            measured: MeasuredUsage {
                operations: own.measured_operations,
                tokens: own.measured_tokens,
                cost,
            },
            inconclusive: InconclusiveCharge {
                operations: own.inconclusive_operations,
                tokens: own.inconclusive_tokens,
                cost_micros: own.inconclusive_micros,
            },
            limits: EffectiveLimits {
                tokens: account.token_limit,
                cost_micros: account.cost_limit,
            },
        }
    }

    /// The allowance as it stands now.
    pub fn snapshot(&self) -> SpendSnapshot {
        let account = self.account.lock();
        SpendSnapshot {
            token_limit: account.token_limit,
            cost_limit: account.cost_limit,
            used_tokens: account.used_tokens,
            used_cost: account.used_cost,
            reserved_tokens: account.reserved_tokens,
            reserved_cost: account.reserved_cost,
            unmeasured_operations: account.unmeasured_operations,
            first_attempt: account.first_attempt.clone(),
        }
    }
}

pub(crate) fn lookup<'a>(
    pricing: &'a HashMap<String, PricingConfig>,
    provider_id: &str,
    model: &str,
) -> Option<&'a PricingConfig> {
    pricing
        .get(&format!("{provider_id}/{model}"))
        .or_else(|| crate::domain::services::pricing_resolver::lookup_pricing(pricing, model))
}

/// Micro-dollars (USD per million tokens × tokens is exactly micro-USD) at the
/// route's highest applicable input-side and output-side rates. `None` for a
/// rate that is not a finite non-negative number.
pub(crate) fn worst_case_micros(rate: &PricingConfig, input: u64, output: u64) -> Option<u64> {
    let input_rate = rate
        .input_per_million
        .max(
            rate.cache_creation_per_million
                .unwrap_or(rate.input_per_million * 1.25),
        )
        .max(
            rate.cache_read_per_million
                .unwrap_or(rate.input_per_million * 0.10),
        );
    let output_rate = rate.output_per_million.max(
        rate.reasoning_per_million
            .unwrap_or(rate.output_per_million),
    );
    let micros = input as f64 * input_rate + output as f64 * output_rate;
    (micros.is_finite() && micros >= 0.0 && input_rate >= 0.0 && output_rate >= 0.0)
        .then(|| micros.ceil() as u64)
}

/// What one measured operation is charged: every counted token, and its cost at `price`
/// rounded up to a micro-dollar (`ceil(usd × 1_000_000)`). Without a usable price the
/// reserved cost stands; the last element says whether a price applied. Shared by a child's allowance and a room account.
pub(crate) fn measured_charge(
    price: Option<&PricingConfig>,
    reserved_cost: u64,
    usage: &TokenUsage,
) -> (u64, u64, bool) {
    let tokens = [
        Some(usage.tokens_in),
        Some(usage.tokens_out),
        usage.cache_creation_tokens,
        usage.cache_read_tokens,
    ]
    .into_iter()
    .flatten()
    .fold(0u64, |total, count| total.saturating_add(u64::from(count)));
    let priced = price.and_then(|price| {
        let usd = crate::domain::services::cost_calculator::cost_for_pricing(price, usage);
        (usd.is_finite() && usd >= 0.0).then_some((usd * 1_000_000.0).ceil() as u64)
    });
    (tokens, priced.unwrap_or(reserved_cost), priced.is_some())
}

/// One operation's reserved worst case. Settled exactly once: by
/// [`Reservation::settle`], or, when dropped unsettled, as unknown usage.
#[must_use = "an unsettled reservation is charged in full when dropped"]
pub struct Reservation {
    chain: Vec<Arc<ChildSpend>>,
    tokens: u64,
    cost: u64,
    price: Option<PricingConfig>,
}

impl Reservation {
    /// The request was never sent: give everything back and charge nothing.
    pub fn release(mut self) {
        for node in std::mem::take(&mut self.chain) {
            node.settle_here((self.tokens, self.cost), (0, 0), Settled::Released, false);
        }
    }

    /// Replace the reservation with what the operation measured (`Some`), or
    /// charge the whole reservation when its usage is not established (`None`).
    pub fn settle(&mut self, measured: Option<&TokenUsage>) {
        if self.chain.is_empty() {
            return;
        }
        let (tokens, cost, settled) = match measured {
            Some(usage) => {
                let (tokens, cost, priced) = measured_charge(self.price.as_ref(), self.cost, usage);
                (tokens, cost, Settled::Measured { priced })
            }
            None => (self.tokens, self.cost, Settled::Inconclusive),
        };
        // The chain is nearest first: the first allowance is the issuing child's own.
        for (index, node) in std::mem::take(&mut self.chain).into_iter().enumerate() {
            node.settle_here(
                (self.tokens, self.cost),
                (tokens, cost),
                settled,
                index == 0,
            );
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.settle(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn price(input: f64, output: f64) -> PricingConfig {
        PricingConfig {
            input_per_million: input,
            output_per_million: output,
            cache_creation_per_million: None,
            cache_read_per_million: None,
            reasoning_per_million: None,
        }
    }

    fn policy(tokens: Option<u64>, cost: Option<u64>) -> ChildBudgetPolicy {
        let table = HashMap::from([("m".to_string(), price(1.0, 2.0))]);
        ChildBudgetPolicy::new(tokens, cost, table).expect("a dimension is configured")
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
    fn an_unconfigured_policy_enforces_nothing() {
        assert!(ChildBudgetPolicy::new(None, None, HashMap::new()).is_none());
    }

    #[test]
    fn the_last_fitting_operation_is_allowed_and_the_next_is_refused() {
        let spend = ChildSpend::new(&policy(Some(100), None), None);
        let mut first = spend.reserve("p", "m", 40, 10).expect("50 of 100 fits");
        first.settle(Some(&usage(40, 10)));
        let mut last = spend.reserve("p", "m", 40, 10).expect("exactly 100 fits");
        assert_eq!(
            spend.reserve("p", "m", 1, 0).err(),
            Some(BudgetStop {
                dimension: "token",
                limit: 100
            }),
            "one token over the allowance reserves nothing"
        );
        last.settle(Some(&usage(10, 0)));
        assert_eq!(
            spend.remaining().0,
            Some(40),
            "settled to what was measured"
        );
    }

    #[test]
    fn unknown_usage_is_charged_the_whole_reservation_and_so_is_a_drop() {
        let spend = ChildSpend::new(&policy(Some(100), None), None);
        let mut unknown = spend.reserve("p", "m", 30, 10).expect("fits");
        unknown.settle(None);
        drop(spend.reserve("p", "m", 30, 10).expect("fits"));
        assert_eq!(
            spend.remaining().0,
            Some(20),
            "two unsettled operations, 80 charged"
        );
        assert!(spend.reserve("p", "m", 30, 0).is_err());
    }

    #[test]
    fn a_priced_allowance_is_checked_on_the_route_that_serves_the_request() {
        let spend = ChildSpend::new(&policy(None, Some(100)), None);
        // 40 in * 1 + 10 out * 2 = 60 micro-dollars.
        let mut ok = spend.reserve("p", "m", 40, 10).expect("60 of 100 fits");
        assert_eq!(
            spend
                .reserve("p", "m", 40, 10)
                .err()
                .map(|stop| stop.dimension),
            Some("cost")
        );
        ok.settle(Some(&usage(10, 0)));
        assert_eq!(spend.remaining().1, Some(90));
        assert_eq!(
            spend
                .reserve("p", "unpriced", 1, 1)
                .err()
                .map(|stop| stop.limit),
            Some(100),
            "no price means no budget, never a free call"
        );
    }

    #[test]
    fn a_descendants_spend_is_debited_from_every_ancestor() {
        let policy = policy(Some(100), None);
        let parent = ChildSpend::new(&policy, None);
        let child = ChildSpend::new(&policy, Some(parent.clone()));
        child
            .reserve("p", "m", 50, 0)
            .expect("fits")
            .settle(Some(&usage(50, 0)));
        assert_eq!(
            parent.remaining().0,
            Some(50),
            "the parent paid for its child"
        );
        // A second child is capped by what the parent has left, and a reservation
        // the parent cannot cover is refused without leaving a hold behind.
        let sibling = ChildSpend::new(&policy, Some(parent.clone()));
        assert_eq!(sibling.remaining().0, Some(50));
        let direct = parent
            .reserve("p", "m", 40, 0)
            .expect("the parent still fits 40");
        assert!(
            sibling.reserve("p", "m", 20, 0).is_err(),
            "parent holds 40 of 50"
        );
        assert_eq!(
            sibling.remaining().0,
            Some(50),
            "a refused request holds nothing"
        );
        drop(direct);
    }

    #[test]
    fn a_nested_child_gets_no_more_than_its_parents_remainder() {
        let policy = policy(Some(100), None);
        let parent = ChildSpend::new(&policy, None);
        parent
            .reserve("p", "m", 60, 0)
            .expect("fits")
            .settle(Some(&usage(60, 0)));
        let child = ChildSpend::new(&policy, Some(parent.clone()));
        assert_eq!(child.remaining().0, Some(40));
    }

    /// Half a micro-dollar per input token, so a priced figure is never an integer that float
    /// rounding could push over (`ceil` of `x.5` is stable).
    fn half_micro_policy(tokens: Option<u64>, cost: Option<u64>) -> ChildBudgetPolicy {
        let table = HashMap::from([("m".to_string(), price(0.5, 2.0))]);
        ChildBudgetPolicy::new(tokens, cost, table).expect("a dimension is configured")
    }

    #[test]
    fn story26_5_a_capped_child_reports_what_it_measured_against_its_effective_cap() {
        // $2.00 allowance; 840 001 input tokens at half a micro-dollar each is 420 000.5, which
        // settles as 420 001 micro-dollars.
        let spend = ChildSpend::new(&half_micro_policy(None, Some(2_000_000)), None);
        spend
            .reserve("p", "m", 840_001, 0)
            .expect("fits")
            .settle(Some(&usage(840_001, 0)));
        assert_eq!(
            spend.roster_usage(),
            ChildUsage {
                measured: MeasuredUsage {
                    operations: 1,
                    tokens: 840_001,
                    cost: CostReading::Known { micros: 420_001 },
                },
                inconclusive: InconclusiveCharge::default(),
                limits: EffectiveLimits {
                    tokens: None,
                    cost_micros: Some(2_000_000),
                },
            }
        );
    }

    #[test]
    fn story26_5_a_child_with_no_cost_cap_is_priced_from_its_own_operations() {
        // Only a token cap: nothing is reserved in dollars, yet the measured work is priced.
        let spend = ChildSpend::new(&half_micro_policy(Some(10_000_000), None), None);
        spend
            .reserve("p", "m", 360_001, 0)
            .expect("fits")
            .settle(Some(&usage(360_001, 0)));
        let reading = spend.roster_usage();
        assert_eq!(
            reading.measured.cost,
            CostReading::Known { micros: 180_001 }
        );
        assert_eq!(
            reading.limits,
            EffectiveLimits {
                tokens: Some(10_000_000),
                cost_micros: None,
            },
            "the unit of each limit is its own field"
        );
    }

    #[test]
    fn story26_5_a_missing_price_is_unpriced_never_zero_dollars() {
        let table = ChildBudgetPolicy::new(Some(1_000), None, HashMap::new()).expect("a cap");
        let spend = ChildSpend::new(&table, None);
        spend
            .reserve("p", "m", 40, 10)
            .expect("fits")
            .settle(Some(&usage(40, 10)));
        let reading = spend.roster_usage();
        assert_eq!(reading.measured.tokens, 50);
        assert_eq!(reading.measured.cost, CostReading::Unpriced);

        // One priced and one unpriced operation: the dollars are a lower bound, not the total.
        let mixed = ChildSpend::new(&half_micro_policy(Some(1_000), None), None);
        mixed
            .reserve("p", "m", 11, 0)
            .expect("fits")
            .settle(Some(&usage(11, 0)));
        mixed
            .reserve("p", "unpriced-model", 10, 0)
            .expect("fits")
            .settle(Some(&usage(10, 0)));
        assert_eq!(
            mixed.roster_usage().measured.cost,
            CostReading::AtLeast { micros: 6 }
        );
    }

    #[test]
    fn story26_5_a_held_reservation_is_not_spend_and_an_unknown_charge_is_not_a_measurement() {
        let spend = ChildSpend::new(&policy(None, Some(1_000)), None);
        let before = spend.roster_usage();
        assert_eq!(before.measured, MeasuredUsage::default(), "absent usage");
        assert_eq!(before.inconclusive, InconclusiveCharge::default());

        // Worst case 40 in at the 1.25 cache-write rate + 10 out * 2 = 70 micro-dollars, held for
        // an operation in flight.
        let mut held = spend.reserve("p", "m", 40, 10).expect("fits");
        assert!(spend.remaining().1 < Some(1_000), "the hold is real");
        assert_eq!(spend.roster_usage(), before, "a reservation is not spend");

        // Its usage never established: the whole reservation is charged, and says so.
        held.settle(None);
        let after = spend.roster_usage();
        assert_eq!(
            after.measured,
            MeasuredUsage::default(),
            "still no measurement"
        );
        assert_eq!(
            after.inconclusive,
            InconclusiveCharge {
                operations: 1,
                tokens: 50,
                cost_micros: 70,
            }
        );
    }

    #[test]
    fn story26_5_a_parents_own_figures_exclude_what_its_children_spent() {
        let policy = policy(Some(1_000), None);
        let parent = ChildSpend::new(&policy, None);
        let child = ChildSpend::new(&policy, Some(parent.clone()));
        child
            .reserve("p", "m", 50, 0)
            .expect("fits")
            .settle(Some(&usage(50, 0)));
        assert_eq!(
            parent.remaining().0,
            Some(950),
            "the parent's allowance paid for it"
        );
        assert_eq!(child.roster_usage().measured.tokens, 50);
        assert_eq!(
            parent.roster_usage().measured,
            MeasuredUsage::default(),
            "but the child's row is the only one that shows it"
        );
        parent
            .reserve("p", "m", 30, 0)
            .expect("fits")
            .settle(Some(&usage(30, 0)));
        assert_eq!(parent.roster_usage().measured.tokens, 30);
        assert_eq!(child.roster_usage().measured.tokens, 50);
    }
}
