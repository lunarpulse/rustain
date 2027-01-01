//! Story 26.11 (AC5): a child's provider attempts reserved against the daemon's daily spend cap.
//!
//! The daily cap (`[budget] daily_limit_usd`) is judged against the usage ledger: the rows of
//! today, priced. The daemon's own turns append to that ledger and check it; a child's attempts
//! append to the same one. This module adds only what the ledger cannot say by itself: the
//! attempts that are in flight. Each attempt *holds* its worst case (the same bound a per-child
//! allowance reserves) from before the request is sent until its row is in the ledger, so the
//! ledger's total plus the holds of every concurrent child can never pass the cap. It is not a
//! second account: a hold is released only by the row that replaces it, and a cold start begins
//! with none because every row already written is in the ledger.
//!
//! An attempt whose usage was not established is written with its worst case as the row's
//! counters (provenance `unknown`), so the ledger itself keeps the reservation — unknown cost is
//! never zero, and it survives a restart. A hold whose row could not be written is never
//! released.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::domain::models::AppConfig;
use crate::domain::models::usage::TokenUsage;
use crate::domain::ports::{LedgerReadMode, UsageLedgerPort};
use crate::domain::services::budget_gate;
use crate::infrastructure::subagent::child_budget::{lookup, worst_case_micros};

/// Why the daily cap forbids one attempt. Nothing was sent and nothing is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DailyStop {
    /// The attempt's worst case does not fit in what the day has left.
    Reached,
    /// The serving route has no usable price, so its cost cannot be bounded.
    Unpriced,
    /// Today's spend cannot be established: an unreadable ledger, or rows without a price.
    Unverifiable,
}

impl DailyStop {
    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::Reached => "the daily spend cap would be passed",
            Self::Unpriced => "a daily spend cap is set and the serving model has no price",
            Self::Unverifiable => "a daily spend cap is set and today's spend cannot be verified",
        }
    }
}

/// The daily cap's reservations for one daemon. Shared by every child attempt.
pub struct DailyFunding {
    config: Arc<arc_swap::ArcSwap<AppConfig>>,
    ledger: Arc<dyn UsageLedgerPort>,
    /// Serialises "read the ledger, then hold" and "write the row, then release": an admission
    /// never sees a row and the hold it replaced at once, nor neither.
    turn: tokio::sync::Mutex<()>,
    /// Micro-dollars held for attempts whose row is not in the ledger yet.
    held: AtomicU64,
}

/// One admitted attempt's hold. Dropping it keeps the hold (the attempt's cost is then
/// unknown); only [`DailyGrant::release`] and a written row give it back.
#[must_use = "a dropped grant keeps its hold for the life of the daemon"]
pub struct DailyGrant {
    funding: Arc<DailyFunding>,
    micros: u64,
    worst: TokenUsage,
}

impl std::fmt::Debug for DailyGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DailyGrant")
            .field("micros", &self.micros)
            .finish_non_exhaustive()
    }
}

impl DailyFunding {
    #[must_use]
    pub fn new(
        config: Arc<arc_swap::ArcSwap<AppConfig>>,
        ledger: Arc<dyn UsageLedgerPort>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            ledger,
            turn: tokio::sync::Mutex::new(()),
            held: AtomicU64::new(0),
        })
    }

    /// Micro-dollars held for attempts in flight or unsettled.
    #[must_use]
    pub fn held_micros(&self) -> u64 {
        self.held.load(Ordering::SeqCst)
    }

    fn give_back(&self, micros: u64) {
        let _ = self
            .held
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |held| {
                Some(held.saturating_sub(micros))
            });
    }

    /// Hold the worst case of one attempt on (`provider_id`, `model`): at most `input_ceiling`
    /// prompt tokens and `max_output` completion tokens. `Ok(None)`: no cap is set and nothing
    /// is held.
    ///
    /// # Errors
    ///
    /// The [`DailyStop`] that says why the attempt must not be sent. Nothing is held.
    pub async fn admit(
        self: &Arc<Self>,
        provider_id: &str,
        model: &str,
        input_ceiling: u64,
        max_output: u64,
    ) -> Result<Option<DailyGrant>, DailyStop> {
        let config = self.config.load_full();
        let Some(limit) = config
            .budget
            .daily_limit_usd
            .filter(|limit| limit.is_finite())
        else {
            return Ok(None);
        };
        let rate = lookup(&config.pricing, provider_id, model)
            .filter(|rate| worst_case_micros(rate, 0, 0).is_some())
            .ok_or(DailyStop::Unpriced)?;
        let micros =
            worst_case_micros(rate, input_ceiling, max_output).ok_or(DailyStop::Unpriced)?;
        let worst = worst_case_usage(rate, input_ceiling, max_output);

        let _turn = self.turn.lock().await;
        // The holds are read before the ledger: a row written in between is then counted twice
        // for a moment (a refusal that is too early), never missed.
        let held = self.held.load(Ordering::SeqCst);
        let entries = self
            .ledger
            .read_since(
                crate::infrastructure::clock_util::today_start_unix_ms(),
                LedgerReadMode::Strict {
                    end_unix_ms: i64::MAX,
                },
            )
            .await
            .map_err(|error| {
                tracing::warn!(%error, "daily cap: usage ledger unreadable");
                DailyStop::Unverifiable
            })?;
        if let Some(stop) = budget_gate::daily_budget_stop(&entries, &config) {
            return Err(if stop.unpriced_rows > 0 || stop.unverified_rows > 0 {
                DailyStop::Unverifiable
            } else {
                DailyStop::Reached
            });
        }
        // Spent rounds up and the limit rounds down: the comparison only errs toward refusing.
        let spent = (budget_gate::daily_spend(&entries, &config) * 1_000_000.0).ceil();
        let limit = (limit * 1_000_000.0).floor();
        let fits = spent.is_finite() && spent + held as f64 + micros as f64 <= limit;
        if !fits {
            return Err(DailyStop::Reached);
        }
        self.held.fetch_add(micros, Ordering::SeqCst);
        Ok(Some(DailyGrant {
            funding: Arc::clone(self),
            micros,
            worst,
        }))
    }
}

impl DailyGrant {
    /// The attempt was never sent: give the hold back.
    pub fn release(self) {
        self.funding.give_back(self.micros);
    }

    /// The counters an attempt of unknown usage is written with: its worst case, so the row
    /// that replaces the hold costs what the hold did.
    #[must_use]
    pub fn worst_case_usage(&self) -> &TokenUsage {
        &self.worst
    }

    /// Write the attempt's row with `append`, and only if it was written give the hold back.
    /// Serialised with admissions, so none sees the row and the hold together or neither.
    pub async fn settle<E>(self, append: impl Future<Output = Result<(), E>>) -> Result<(), E> {
        let _turn = self.funding.turn.lock().await;
        let written = append.await;
        if written.is_ok() {
            self.funding.give_back(self.micros);
        }
        written
    }
}

/// Counters whose ledger cost is [`worst_case_micros`]: the input side in whichever of input,
/// cache-creation and cache-read is priced highest, the output side as reasoning when that is
/// priced above the output rate.
fn worst_case_usage(
    rate: &crate::domain::models::pricing::PricingConfig,
    input: u64,
    output: u64,
) -> TokenUsage {
    let count = |tokens: u64| u32::try_from(tokens).unwrap_or(u32::MAX);
    let creation_rate = rate
        .cache_creation_per_million
        .unwrap_or(rate.input_per_million * 1.25);
    let read_rate = rate
        .cache_read_per_million
        .unwrap_or(rate.input_per_million * 0.10);
    let (mut tokens_in, mut creation, mut read) = (0, None, None);
    if rate.input_per_million >= creation_rate && rate.input_per_million >= read_rate {
        tokens_in = count(input);
    } else if creation_rate >= read_rate {
        creation = Some(count(input));
    } else {
        read = Some(count(input));
    }
    let reasoning = rate
        .reasoning_per_million
        .is_some_and(|reasoning| reasoning > rate.output_per_million)
        .then(|| count(output));
    TokenUsage {
        tokens_in,
        tokens_out: count(output),
        parent_ctx: 0,
        cache_creation_tokens: creation,
        cache_read_tokens: read,
        reasoning_tokens: reasoning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::errors::StorageError;
    use crate::domain::models::pricing::PricingConfig;
    use crate::domain::models::usage::{UsageInfo, UsageLedgerEntry};
    use crate::domain::services::cost_calculator::{
        cost_for_entry,
        test_support::{ledger_row, pricing},
    };

    /// An in-memory ledger every read returns whole; appends can be made to fail.
    #[derive(Default)]
    struct Rows {
        rows: parking_lot::Mutex<Vec<UsageLedgerEntry>>,
        fail: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl UsageLedgerPort for Rows {
        async fn append(&self, entry: UsageLedgerEntry) -> Result<(), StorageError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(StorageError::IoError("full".into()));
            }
            self.rows.lock().push(entry);
            Ok(())
        }
        async fn read_session(&self, _: &str) -> Result<Vec<UsageLedgerEntry>, StorageError> {
            Ok(self.rows.lock().clone())
        }
        async fn read_since(
            &self,
            _: i64,
            _: LedgerReadMode,
        ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
            Ok(self.rows.lock().clone())
        }
    }

    /// `$1` per million input tokens, nothing else priced: a request of `n` input tokens holds
    /// `n` micro-dollars.
    fn fund(limit: Option<f64>, rows: &Arc<Rows>) -> Arc<DailyFunding> {
        let mut config = AppConfig::default();
        config.pricing = pricing("m", 1.0, 0.0, 0.0, Some(0.0));
        config.budget.daily_limit_usd = limit;
        DailyFunding::new(
            Arc::new(arc_swap::ArcSwap::from_pointee(config)),
            rows.clone(),
        )
    }

    fn spent_row(micros: u32) -> UsageLedgerEntry {
        let mut row = ledger_row(
            &UsageInfo {
                input_tokens: micros,
                output_tokens: 0,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
                reasoning_tokens: None,
                counters_observed: true,
            },
            "m",
        );
        row.provenance = Some(crate::domain::models::UsageProvenance::Observed);
        row
    }

    #[tokio::test]
    async fn without_a_cap_nothing_is_held_and_an_unpriced_route_is_refused_under_one() {
        let rows = Arc::new(Rows::default());
        assert!(
            fund(None, &rows)
                .admit("p", "m", 10, 10)
                .await
                .unwrap()
                .is_none()
        );
        let capped = fund(Some(1.0), &rows);
        assert_eq!(
            capped.admit("p", "other", 1, 1).await.err(),
            Some(DailyStop::Unpriced)
        );
        assert_eq!(capped.held_micros(), 0);
    }

    #[tokio::test]
    async fn concurrent_attempts_can_never_hold_more_than_the_day_has_left() {
        let rows = Arc::new(Rows::default());
        // $1.00 cap, $0.30 already spent: 700_000 micro-dollars left.
        rows.rows.lock().push(spent_row(300_000));
        let funding = fund(Some(1.0), &rows);
        let attempts = (0..8).map(|_| {
            let funding = funding.clone();
            tokio::spawn(async move { funding.admit("p", "m", 300_000, 0).await })
        });
        let mut admitted = 0;
        for attempt in attempts {
            match attempt.await.unwrap() {
                Ok(Some(_)) => admitted += 1,
                Err(DailyStop::Reached) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(admitted, 2, "300k + 300k fits in 700k, a third does not");
        assert_eq!(funding.held_micros(), 600_000);
    }

    #[tokio::test]
    async fn a_hold_is_given_back_by_its_row_or_a_release_and_never_by_a_failed_write() {
        let rows = Arc::new(Rows::default());
        let funding = fund(Some(1.0), &rows);
        let sent = funding.admit("p", "m", 400_000, 0).await.unwrap().unwrap();
        let unsent = funding.admit("p", "m", 400_000, 0).await.unwrap().unwrap();
        assert_eq!(funding.held_micros(), 800_000);
        // Never sent: nothing was spent.
        unsent.release();
        assert_eq!(funding.held_micros(), 400_000);
        // The row could not be written: the hold stays, so the cost is not forgotten.
        rows.fail.store(true, Ordering::SeqCst);
        let failed = sent.settle(async { rows.append(spent_row(1)).await }).await;
        assert!(failed.is_err());
        assert_eq!(funding.held_micros(), 400_000);
        // Written: the row replaces the hold, once.
        rows.fail.store(false, Ordering::SeqCst);
        let again = funding.admit("p", "m", 100_000, 0).await.unwrap().unwrap();
        again
            .settle(async { rows.append(spent_row(90_000)).await })
            .await
            .unwrap();
        assert_eq!(funding.held_micros(), 400_000);
        assert_eq!(
            funding.admit("p", "m", 600_000, 0).await.err(),
            Some(DailyStop::Reached),
            "90k spent + 400k still held + 600k does not fit"
        );
        assert!(funding.admit("p", "m", 510_000, 0).await.is_ok());
    }

    #[tokio::test]
    async fn a_day_already_at_the_cap_or_with_unpriced_rows_admits_nothing() {
        let rows = Arc::new(Rows::default());
        rows.rows.lock().push(spent_row(1_000_000));
        let funding = fund(Some(1.0), &rows);
        assert_eq!(
            funding.admit("p", "m", 0, 0).await.err(),
            Some(DailyStop::Reached)
        );
        let rows = Arc::new(Rows::default());
        let mut unpriced = spent_row(5);
        unpriced.model = "mystery".into();
        rows.rows.lock().push(unpriced);
        assert_eq!(
            fund(Some(1.0), &rows).admit("p", "m", 1, 0).await.err(),
            Some(DailyStop::Unverifiable)
        );
    }

    #[test]
    fn the_row_of_an_unknown_attempt_costs_what_its_hold_did() {
        let rates = [
            (1.0, 2.0, None, None, None),
            (1.0, 2.0, Some(9.0), Some(0.5), Some(7.0)),
            (1.0, 2.0, Some(0.2), Some(8.0), None),
            (3.0, 15.0, None, None, None),
        ];
        for (input, output, creation, read, reasoning) in rates {
            let rate = PricingConfig {
                input_per_million: input,
                output_per_million: output,
                cache_creation_per_million: creation,
                cache_read_per_million: read,
                reasoning_per_million: reasoning,
            };
            let hold = worst_case_micros(&rate, 120_000, 4_096).unwrap();
            let mut row = spent_row(0);
            row.usage = worst_case_usage(&rate, 120_000, 4_096);
            let table = std::collections::HashMap::from([("m".to_owned(), rate)]);
            let micros = cost_for_entry(&row, &table).unwrap() * 1_000_000.0;
            assert!(
                (micros - hold as f64).abs() <= 1.0,
                "row {micros} vs hold {hold}"
            );
        }
    }
}
