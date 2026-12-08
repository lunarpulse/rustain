//! Pure daily-budget calculations shared by interactive and unattended turns.

use crate::domain::models::{AppConfig, UsageProvenance, usage::UsageLedgerEntry};
use crate::domain::services::cost_calculator;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BudgetStop {
    pub limit_usd: f64,
    pub spent_usd: f64,
    /// Rows of the day that used tokens but have no tariff: their spend is
    /// unknown, so the gate fails closed rather than skipping them.
    pub unpriced_rows: usize,
    /// Rows whose spend cannot be verified: receipts settled with Unknown
    /// provenance (zero placeholder counters), or priced only by a model-only
    /// tariff that several configured entries share. Fail closed like unpriced rows.
    pub unverified_rows: usize,
}

/// Sum priced ledger entries; callers select the relevant day.
pub fn daily_spend(entries: &[UsageLedgerEntry], config: &AppConfig) -> f64 {
    cost_calculator::cumulative_cost(entries, &config.pricing)
}

/// An unset or non-finite limit disables the unattended-turn gate.
pub fn daily_budget_stop(entries: &[UsageLedgerEntry], config: &AppConfig) -> Option<BudgetStop> {
    let limit_usd = config
        .budget
        .daily_limit_usd
        .filter(|limit| limit.is_finite())?;
    let spent_usd = daily_spend(entries, config);
    let serving = cost_calculator::serving_entries(&config.failover);
    let used = |entry: &&UsageLedgerEntry| {
        let usage = &entry.usage;
        usage.tokens_in > 0
            || usage.tokens_out > 0
            || usage.cache_creation_tokens.unwrap_or(0) > 0
            || usage.cache_read_tokens.unwrap_or(0) > 0
    };
    let unpriced_rows = entries
        .iter()
        .filter(used)
        .filter(|entry| cost_calculator::cost_for_entry(entry, &config.pricing).is_none())
        .count();
    // Unknown-provenance receipts are ordinary (a call that reported no usage)
    // unless a failover table is configured: only then can one be the failed-open
    // placeholder of an unverifiable replacement, so only then does it fail closed.
    let failover_configured = !config.failover.is_empty();
    let unverified_rows = entries
        .iter()
        .filter(|entry| {
            (failover_configured && entry.provenance == Some(UsageProvenance::Unknown))
                || (used(entry)
                    && cost_calculator::fallback_is_ambiguous(&config.pricing, &serving, entry))
        })
        .count();
    (spent_usd >= limit_usd || unpriced_rows > 0 || unverified_rows > 0).then_some(BudgetStop {
        limit_usd,
        spent_usd,
        unpriced_rows,
        unverified_rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::usage::UsageInfo;
    use crate::domain::services::cost_calculator::test_support::{ledger_row, pricing};

    #[test]
    fn daily_stop_threshold_and_disabled_limits() {
        let mut config = AppConfig::default();
        config.pricing = pricing("model", 1.0, 0.0, 0.0, None);
        let usage = UsageInfo {
            input_tokens: 1_000_000,
            output_tokens: 0,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            reasoning_tokens: None,
            counters_observed: false,
        };
        let entries = [ledger_row(&usage, "model")];
        for (limit, stopped) in [
            (None, false),
            (Some(1.01), false),
            (Some(1.0), true),
            (Some(0.99), true),
            (Some(f64::NAN), false),
            (Some(f64::INFINITY), false),
            (Some(f64::NEG_INFINITY), false),
        ] {
            config.budget.daily_limit_usd = limit;
            let result = daily_budget_stop(&entries, &config);
            assert_eq!(result.is_some(), stopped, "limit: {limit:?}");
            if let Some(stop) = result {
                assert_eq!(stop.limit_usd, limit.unwrap());
                assert_eq!(stop.spent_usd, 1.0);
            }
        }
    }

    #[test]
    fn an_unpriced_row_with_usage_fails_the_daily_gate_closed_and_pair_tariffs_count() {
        let mut config = AppConfig::default();
        config.pricing = pricing("model", 1.0, 0.0, 0.0, None);
        config.budget.daily_limit_usd = Some(100.0);
        let usage = UsageInfo {
            input_tokens: 1_000_000,
            output_tokens: 0,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            reasoning_tokens: None,
            counters_observed: false,
        };
        let unpriced = ledger_row(&usage, "other");
        let stop =
            daily_budget_stop(std::slice::from_ref(&unpriced), &config).expect("fails closed");
        assert_eq!(stop.unpriced_rows, 1);
        let mut pair = config.pricing["model"].clone();
        pair.input_per_million = 50.0;
        config
            .pricing
            .insert(format!("{}/other", unpriced.provider_id), pair);
        assert_eq!(
            daily_budget_stop(std::slice::from_ref(&unpriced), &config),
            None
        );
        assert_eq!(daily_spend(&[unpriced], &config), 50.0);
    }

    #[test]
    fn unknown_provenance_and_shared_model_fallbacks_fail_the_daily_gate_closed() {
        use crate::domain::models::failover::{FailoverConfig, FailoverRouteConfig, ModelTarget};
        let mut config = AppConfig::default();
        config.pricing = pricing("model", 1.0, 0.0, 0.0, None);
        config.budget.daily_limit_usd = Some(100.0);
        let empty = UsageInfo {
            input_tokens: 0,
            output_tokens: 0,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            reasoning_tokens: None,
            counters_observed: false,
        };
        let mut unknown = ledger_row(&empty, "model");
        unknown.provenance = Some(UsageProvenance::Unknown);
        assert_eq!(
            daily_budget_stop(&[unknown.clone()], &config),
            None,
            "without a failover table an unknown-provenance row is an ordinary receipt"
        );
        config.failover = FailoverConfig {
            roles: Default::default(),
            routes: vec![FailoverRouteConfig {
                provider: "a".into(),
                model: "model-a".into(),
                alternatives: vec![ModelTarget::new("b", "model-b")],
            }],
        };
        let stop = daily_budget_stop(&[unknown], &config).expect("unverified row stops");
        assert_eq!(stop.unverified_rows, 1);

        let used = UsageInfo {
            input_tokens: 10,
            ..empty
        };
        let mut row = ledger_row(&used, "model");
        row.provenance = Some(UsageProvenance::Observed);
        assert_eq!(daily_budget_stop(&[row.clone()], &config), None);
        config.failover = FailoverConfig {
            roles: Default::default(),
            routes: vec![FailoverRouteConfig {
                provider: row.provider_id.clone(),
                model: "model".into(),
                alternatives: vec![ModelTarget::new("other-entry", "model")],
            }],
        };
        let stop = daily_budget_stop(&[row], &config).expect("shared model-only tariff stops");
        assert_eq!(stop.unverified_rows, 1);
    }

    #[test]
    fn a_fully_cached_row_with_no_ordinary_counters_is_still_billable() {
        let mut config = AppConfig::default();
        config.pricing = pricing("model", 1.0, 0.0, 0.0, None);
        config.budget.daily_limit_usd = Some(100.0);
        let usage = UsageInfo {
            input_tokens: 0,
            output_tokens: 0,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: Some(1_000),
            reasoning_tokens: None,
            counters_observed: true,
        };
        let cached = ledger_row(&usage, "unpriced-model");
        let stop = daily_budget_stop(&[cached], &config).expect("flagged unpriced");
        assert_eq!(stop.unpriced_rows, 1);
    }
}
