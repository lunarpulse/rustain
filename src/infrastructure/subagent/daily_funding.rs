//! Story 26.11 (AC5): every provider attempt of a capped daemon, its own and its workers',
//! reserved against the daily spend cap.
//!
//! The daily cap (`[budget] daily_limit_usd`) is judged against the usage ledger: the rows of
//! today, priced. Each attempt the daemon dispatches appends one row to that ledger. This module
//! adds only what the ledger cannot say by itself: the attempts that are in flight. Each attempt
//! *holds* its worst case (the same bound a per-child allowance reserves) from before the request
//! is sent until its row is in the ledger, so the ledger's total plus the holds of every
//! concurrent attempt can never pass the cap. It is not a second account: a hold is released
//! only by the row that replaces it.
//!
//! An attempt whose usage was not proved is written with its worst case as the row's counters
//! (provenance `unknown`), so the ledger itself keeps the reservation: unknown cost is never zero.
//!
//! Every hold is first made durable as an *intent*: a small file, named for the day it was made
//! on, that holds the conservative row. The attempt's own row removes it. An intent that outlives
//! its process (a failed append, a `SIGKILL` in flight) is reconciled by the next daemon's first
//! admission: its conservative row is appended once (an identical row already present is not
//! written again) and the file removed. An intent of a live process is never touched.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::domain::models::AppConfig;
use crate::domain::models::UsageProvenance;
use crate::domain::models::usage::{TokenUsage, UsageLedgerEntry};
use crate::domain::ports::{LedgerReadMode, UsageLedgerPort};
use crate::domain::services::{budget_gate, cost_calculator};
use crate::infrastructure::subagent::child_budget::{lookup, worst_case_micros};

/// Why the daily cap forbids one attempt. Nothing was sent and nothing is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DailyStop {
    /// The attempt's worst case does not fit in what the day has left.
    Reached,
    /// The serving route has no usable price, so its cost cannot be bounded.
    Unpriced,
    /// Two provider entries serve the model and only a model-only tariff prices it.
    Ambiguous,
    /// Today's spend cannot be established: an unreadable ledger, rows without a price, or a
    /// hold that cannot be made durable.
    Unverifiable,
}

impl DailyStop {
    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::Reached => "the daily spend cap would be passed",
            Self::Unpriced => "a daily spend cap is set and the serving model has no price",
            Self::Ambiguous => {
                "a daily spend cap is set and several provider entries share the model's tariff"
            }
            Self::Unverifiable => "a daily spend cap is set and today's spend cannot be verified",
        }
    }
}

/// The daily cap's reservations for one daemon. Shared by every attempt it dispatches.
pub struct DailyFunding {
    config: Arc<arc_swap::ArcSwap<AppConfig>>,
    ledger: Arc<dyn UsageLedgerPort>,
    /// Where holds are made durable; `None` keeps them in memory only.
    intents: Option<PathBuf>,
    /// Serialises "read the ledger, then hold" and "write the row, then release": an admission
    /// never sees a row and the hold it replaced at once, nor neither.
    turn: tokio::sync::Mutex<()>,
    /// Micro-dollars held for attempts whose row is not in the ledger yet.
    held: AtomicU64,
    seq: AtomicU64,
    /// Whether the intents of dead processes were reconciled (under `turn`).
    reconciled: std::sync::atomic::AtomicBool,
}

/// One admitted attempt's hold. Dropping it keeps the hold (the attempt's cost is then
/// unknown); only [`DailyGrant::release`] and a written row give it back.
#[must_use = "a dropped grant keeps its hold for the life of the daemon"]
pub struct DailyGrant {
    funding: Arc<DailyFunding>,
    micros: u64,
    worst: TokenUsage,
    intent: Option<PathBuf>,
}

impl std::fmt::Debug for DailyGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DailyGrant")
            .field("micros", &self.micros)
            .finish_non_exhaustive()
    }
}

/// The durable form of a hold.
#[derive(serde::Serialize, serde::Deserialize)]
struct Intent {
    pid: u32,
    start: Option<u64>,
    /// The conservative row, stamped at the moment of the hold: the day it is charged to.
    entry: UsageLedgerEntry,
}

/// Start time of `pid` in clock ticks since boot, where the platform says it.
fn process_start(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Field 22; `comm` may hold spaces and parens, so count after the last ')'.
        stat.rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(19)?
            .parse()
            .ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// Whether the process that made `intent` still runs: its pid is alive and, where start times
/// are known, is the same process. Our own intents are live.
fn owner_is_live(intent: &Intent) -> bool {
    if intent.pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        // Signal 0 only probes: EPERM is another user's live process.
        let alive = unsafe { libc::kill(intent.pid as libc::pid_t, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !alive {
            return false;
        }
        // A killed process not yet reaped still answers the probe.
        #[cfg(target_os = "linux")]
        if std::fs::read_to_string(format!("/proc/{}/stat", intent.pid))
            .ok()
            .and_then(|stat| {
                stat.rsplit_once(')')
                    .map(|(_, rest)| rest.trim_start().starts_with('Z'))
            })
            .unwrap_or(true)
        {
            return false;
        }
        match (intent.start, process_start(intent.pid)) {
            (Some(made), Some(now)) => made == now,
            _ => true,
        }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn same_row(a: &UsageLedgerEntry, b: &UsageLedgerEntry) -> bool {
    a.timestamp_ms == b.timestamp_ms
        && a.session_id == b.session_id
        && a.provider_id == b.provider_id
        && a.model == b.model
        && a.child == b.child
        && a.usage.tokens_in == b.usage.tokens_in
        && a.usage.tokens_out == b.usage.tokens_out
        && a.usage.cache_creation_tokens == b.usage.cache_creation_tokens
        && a.usage.cache_read_tokens == b.usage.cache_read_tokens
        && a.usage.reasoning_tokens == b.usage.reasoning_tokens
}

impl DailyFunding {
    #[must_use]
    pub fn new(
        config: Arc<arc_swap::ArcSwap<AppConfig>>,
        ledger: Arc<dyn UsageLedgerPort>,
        intents: Option<PathBuf>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            ledger,
            intents,
            turn: tokio::sync::Mutex::new(()),
            held: AtomicU64::new(0),
            seq: AtomicU64::new(0),
            reconciled: std::sync::atomic::AtomicBool::new(false),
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

    /// Append the conservative rows of intents whose process is gone, once each. Called with
    /// `turn` held. An error leaves the files for the next try.
    async fn reconcile(&self) -> Result<(), ()> {
        let Some(dir) = &self.intents else {
            return Ok(());
        };
        let mut files = match tokio::fs::read_dir(dir).await {
            Ok(files) => files,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                tracing::warn!(%error, "daily cap: holds directory unreadable");
                return Err(());
            }
        };
        while let Ok(Some(file)) = files.next_entry().await {
            let path = file.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Ok(text) = tokio::fs::read_to_string(&path).await else {
                return Err(());
            };
            let intent: Intent = match serde_json::from_str(&text) {
                Ok(intent) => intent,
                Err(error) => {
                    tracing::warn!(%error, path = %path.display(), "daily cap: a hold is unreadable");
                    return Err(());
                }
            };
            if owner_is_live(&intent) {
                continue;
            }
            // Written already by an earlier, interrupted reconciliation: not written twice.
            let present = self
                .ledger
                .read_since(
                    intent.entry.timestamp_ms,
                    LedgerReadMode::Strict {
                        end_unix_ms: i64::MAX,
                    },
                )
                .await
                .map_err(|_| ())?
                .iter()
                .any(|row| same_row(row, &intent.entry));
            if !present {
                self.ledger.append(intent.entry).await.map_err(|error| {
                    tracing::warn!(%error, "daily cap: a hold could not be written to the ledger");
                })?;
            }
            tokio::fs::remove_file(&path).await.map_err(|_| ())?;
        }
        Ok(())
    }

    async fn write_intent(&self, entry: &UsageLedgerEntry) -> Result<Option<PathBuf>, ()> {
        let Some(dir) = &self.intents else {
            return Ok(None);
        };
        tokio::fs::create_dir_all(dir).await.map_err(|_| ())?;
        let pid = std::process::id();
        let name = format!(
            "{}-{pid}-{}.json",
            entry.timestamp_ms,
            self.seq.fetch_add(1, Ordering::SeqCst)
        );
        let path = dir.join(&name);
        let temporary = dir.join(format!("{name}.tmp"));
        let body = serde_json::to_vec(&Intent {
            pid,
            start: process_start(pid),
            entry: entry.clone(),
        })
        .map_err(|_| ())?;
        {
            use tokio::io::AsyncWriteExt as _;
            let mut file = tokio::fs::File::create(&temporary).await.map_err(|_| ())?;
            file.write_all(&body).await.map_err(|_| ())?;
            file.sync_all().await.map_err(|_| ())?;
        }
        tokio::fs::rename(&temporary, &path).await.map_err(|_| ())?;
        // The rename is durable once the directory is.
        if let Ok(directory) = tokio::fs::File::open(dir).await {
            let _ = directory.sync_all().await;
        }
        Ok(Some(path))
    }

    /// Hold the worst case of one attempt shaped like `proto` (its route, session and
    /// attribution): at most `input_ceiling` prompt tokens and `max_output` completion tokens.
    /// `Ok(None)`: no cap is set and nothing is held.
    ///
    /// # Errors
    ///
    /// The [`DailyStop`] that says why the attempt must not be sent. Nothing is held.
    pub async fn admit(
        self: &Arc<Self>,
        proto: Box<UsageLedgerEntry>,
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
        let (provider_id, model) = (proto.provider_id.as_str(), proto.model.as_str());
        let rate = lookup(&config.pricing, provider_id, model)
            .filter(|rate| worst_case_micros(rate, 0, 0).is_some())
            .ok_or(DailyStop::Unpriced)?;
        // A model-only tariff that several configured entries share prices none of them: the
        // row this attempt writes would be one the daily gate rejects as unverified.
        let serving = cost_calculator::serving_entries(&config.failover);
        if cost_calculator::fallback_is_ambiguous(&config.pricing, &serving, &proto) {
            return Err(DailyStop::Ambiguous);
        }
        let micros =
            worst_case_micros(rate, input_ceiling, max_output).ok_or(DailyStop::Unpriced)?;
        let worst = worst_case_usage(rate, input_ceiling, max_output);

        let _turn = self.turn.lock().await;
        if !self.reconciled.load(Ordering::SeqCst) {
            self.reconcile()
                .await
                .map_err(|()| DailyStop::Unverifiable)?;
            self.reconciled.store(true, Ordering::SeqCst);
        }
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
        let mut conservative = (*proto).clone();
        conservative.timestamp_ms = chrono::Utc::now().timestamp_millis();
        conservative.usage = TokenUsage {
            parent_ctx: proto.usage.parent_ctx,
            ..worst.clone()
        };
        conservative.provenance = Some(UsageProvenance::Unknown);
        // Durable before it counts: a hold that cannot be made durable is no hold.
        let intent = self
            .write_intent(&conservative)
            .await
            .map_err(|()| DailyStop::Unverifiable)?;
        self.held.fetch_add(micros, Ordering::SeqCst);
        Ok(Some(DailyGrant {
            funding: Arc::clone(self),
            micros,
            worst,
            intent,
        }))
    }
}

impl DailyGrant {
    fn discard_intent(&self) {
        if let Some(path) = &self.intent
            && let Err(error) = std::fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "daily cap: a settled hold could not be removed");
        }
    }

    /// The attempt was never sent: give the hold back and forget the intent.
    pub fn release(self) {
        self.funding.give_back(self.micros);
        self.discard_intent();
    }

    /// The counters an attempt of unknown usage is written with: its worst case, so the row
    /// that replaces the hold costs what the hold did.
    #[must_use]
    pub fn worst_case_usage(&self) -> &TokenUsage {
        &self.worst
    }

    /// Write the attempt's row with `append`, and only if it was written give the hold back and
    /// forget the intent. Serialised with admissions, so none sees the row and the hold together
    /// or neither.
    pub async fn settle<E>(self, append: impl Future<Output = Result<(), E>>) -> Result<(), E> {
        let _turn = self.funding.turn.lock().await;
        let written = append.await;
        if written.is_ok() {
            self.funding.give_back(self.micros);
            self.discard_intent();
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
    use crate::domain::models::failover::{FailoverConfig, FailoverRouteConfig, ModelTarget};
    use crate::domain::models::pricing::PricingConfig;
    use crate::domain::models::usage::UsageInfo;
    use crate::domain::services::cost_calculator::{
        cost_for_entry,
        test_support::{ledger_row, pricing},
    };

    /// An in-memory ledger every read returns whole; appends can be made to fail, and the
    /// first read can be held at the door.
    #[derive(Default)]
    struct Rows {
        rows: parking_lot::Mutex<Vec<UsageLedgerEntry>>,
        fail: std::sync::atomic::AtomicBool,
        reads: AtomicU64,
        /// When set, the first read announces itself and waits to be let go.
        door: parking_lot::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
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
            self.reads.fetch_add(1, Ordering::SeqCst);
            let door = self.door.lock().take();
            if let Some((entered, go)) = door {
                entered.notify_one();
                go.notified().await;
            }
            Ok(self.rows.lock().clone())
        }
    }

    /// `$1` per million input tokens, nothing else priced: a request of `n` input tokens holds
    /// `n` micro-dollars.
    fn fund(
        limit: Option<f64>,
        rows: &Arc<Rows>,
        intents: Option<&std::path::Path>,
    ) -> Arc<DailyFunding> {
        let mut config = AppConfig::default();
        config.pricing = pricing("m", 1.0, 0.0, 0.0, Some(0.0));
        config.budget.daily_limit_usd = limit;
        DailyFunding::new(
            Arc::new(arc_swap::ArcSwap::from_pointee(config)),
            rows.clone(),
            intents.map(std::path::Path::to_path_buf),
        )
    }

    fn proto(model: &str) -> UsageLedgerEntry {
        let mut row = ledger_row(
            &UsageInfo {
                input_tokens: 0,
                output_tokens: 0,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
                reasoning_tokens: None,
                counters_observed: false,
            },
            model,
        );
        row.timestamp_ms = chrono::Utc::now().timestamp_millis();
        row
    }

    fn spent_row(micros: u32) -> UsageLedgerEntry {
        let mut row = proto("m");
        row.usage.tokens_in = micros;
        row.provenance = Some(UsageProvenance::Observed);
        row
    }

    fn intent_files(dir: &std::path::Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|files| {
                files
                    .flatten()
                    .map(|file| file.path())
                    .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The pid of a process that has ended and been reaped.
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().expect("true");
        let pid = child.id();
        child.wait().expect("wait");
        pid
    }

    /// Pretend the intent was made by the process `pid`: what a restart finds.
    fn made_by(path: &std::path::Path, pid: u32) {
        let mut intent: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        intent["pid"] = pid.into();
        intent["start"] = serde_json::Value::Null;
        std::fs::write(path, serde_json::to_vec(&intent).unwrap()).unwrap();
    }

    #[tokio::test]
    async fn without_a_cap_nothing_is_held_and_an_unpriced_route_is_refused_under_one() {
        let rows = Arc::new(Rows::default());
        assert!(
            fund(None, &rows, None)
                .admit(Box::new(proto("m")), 10, 10)
                .await
                .unwrap()
                .is_none()
        );
        let capped = fund(Some(1.0), &rows, None);
        assert_eq!(
            capped.admit(Box::new(proto("other")), 1, 1).await.err(),
            Some(DailyStop::Unpriced)
        );
        assert_eq!(capped.held_micros(), 0);
    }

    #[tokio::test]
    async fn a_model_only_tariff_shared_by_two_entries_is_refused_before_the_first_send() {
        let rows = Arc::new(Rows::default());
        let funding = {
            let mut config = AppConfig::default();
            config.pricing = pricing("m", 1.0, 0.0, 0.0, Some(0.0));
            config.budget.daily_limit_usd = Some(1.0);
            config.failover = FailoverConfig {
                roles: Default::default(),
                routes: vec![FailoverRouteConfig {
                    provider: "p".into(),
                    model: "m".into(),
                    alternatives: vec![ModelTarget::new("q", "m")],
                }],
            };
            let config = Arc::new(arc_swap::ArcSwap::from_pointee(config));
            (
                DailyFunding::new(config.clone(), rows.clone(), None),
                config,
            )
        };
        assert_eq!(
            funding.0.admit(Box::new(proto("m")), 1, 0).await.err(),
            Some(DailyStop::Ambiguous),
            "no row exists yet, and the route is already ambiguous"
        );
        // A tariff of the serving pair itself prices it.
        let mut config = (**funding.1.load()).clone();
        config.pricing.insert(
            "p/m".into(),
            PricingConfig {
                input_per_million: 1.0,
                output_per_million: 0.0,
                cache_creation_per_million: Some(0.0),
                cache_read_per_million: Some(0.0),
                reasoning_per_million: None,
            },
        );
        funding.1.store(Arc::new(config));
        assert!(
            funding
                .0
                .admit(Box::new(proto("m")), 1, 0)
                .await
                .unwrap()
                .is_some()
        );
    }

    /// The first admission's ledger read is held at the door while a second is scheduled: the
    /// second cannot read the ledger, or add its hold, until the first has added its own.
    #[tokio::test]
    async fn a_second_admission_waits_behind_the_first_ones_ledger_read() {
        let rows = Arc::new(Rows::default());
        rows.rows.lock().push(spent_row(300_000));
        let (entered, go) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        *rows.door.lock() = Some((entered.clone(), go.clone()));
        // 700_000 left: one of the two 400_000 holds fits.
        let funding = fund(Some(1.0), &rows, None);
        let first = tokio::spawn({
            let funding = funding.clone();
            async move { funding.admit(Box::new(proto("m")), 400_000, 0).await }
        });
        entered.notified().await;
        let second = tokio::spawn({
            let funding = funding.clone();
            async move { funding.admit(Box::new(proto("m")), 400_000, 0).await }
        });
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            rows.reads.load(Ordering::SeqCst),
            1,
            "the second read the ledger"
        );
        assert_eq!(funding.held_micros(), 0);
        go.notify_one();
        let (first, second) = (first.await.unwrap(), second.await.unwrap());
        assert_eq!(
            [first.is_ok(), second.is_ok()]
                .iter()
                .filter(|ok| **ok)
                .count(),
            1,
            "{first:?} {second:?}"
        );
        assert_eq!(funding.held_micros(), 400_000);
    }

    #[tokio::test]
    async fn concurrent_attempts_can_never_hold_more_than_the_day_has_left() {
        let rows = Arc::new(Rows::default());
        // $1.00 cap, $0.30 already spent: 700_000 micro-dollars left.
        rows.rows.lock().push(spent_row(300_000));
        let funding = fund(Some(1.0), &rows, None);
        let attempts = (0..8).map(|_| {
            let funding = funding.clone();
            tokio::spawn(async move { funding.admit(Box::new(proto("m")), 300_000, 0).await })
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
        let dir = tempfile::tempdir().unwrap();
        let funding = fund(Some(1.0), &rows, Some(dir.path()));
        let sent = funding
            .admit(Box::new(proto("m")), 400_000, 0)
            .await
            .unwrap()
            .unwrap();
        let unsent = funding
            .admit(Box::new(proto("m")), 400_000, 0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(funding.held_micros(), 800_000);
        assert_eq!(intent_files(dir.path()).len(), 2, "each hold is durable");
        // Never sent: nothing was spent, and nothing is owed.
        unsent.release();
        assert_eq!(funding.held_micros(), 400_000);
        assert_eq!(intent_files(dir.path()).len(), 1);
        // The row could not be written: the hold and its intent stay.
        rows.fail.store(true, Ordering::SeqCst);
        let failed = sent.settle(async { rows.append(spent_row(1)).await }).await;
        assert!(failed.is_err());
        assert_eq!(funding.held_micros(), 400_000);
        assert_eq!(intent_files(dir.path()).len(), 1);
        // Written: the row replaces the hold, once.
        rows.fail.store(false, Ordering::SeqCst);
        let again = funding
            .admit(Box::new(proto("m")), 100_000, 0)
            .await
            .unwrap()
            .unwrap();
        again
            .settle(async { rows.append(spent_row(90_000)).await })
            .await
            .unwrap();
        assert_eq!(funding.held_micros(), 400_000);
        assert_eq!(intent_files(dir.path()).len(), 1);
        assert_eq!(
            funding.admit(Box::new(proto("m")), 600_000, 0).await.err(),
            Some(DailyStop::Reached),
            "90k spent + 400k still held + 600k does not fit"
        );
        assert!(
            funding
                .admit(Box::new(proto("m")), 510_000, 0)
                .await
                .is_ok()
        );
    }

    /// An attempt whose row could not be written, or whose process was killed in flight, leaves
    /// its durable hold; the next process appends its conservative row once and only then.
    #[tokio::test]
    async fn a_dead_processes_hold_becomes_one_conservative_row_and_a_live_ones_is_left() {
        let rows = Arc::new(Rows::default());
        let dir = tempfile::tempdir().unwrap();
        let funding = fund(Some(1.0), &rows, Some(dir.path()));
        let grant = funding
            .admit(Box::new(proto("m")), 400_000, 0)
            .await
            .unwrap()
            .unwrap();
        rows.fail.store(true, Ordering::SeqCst);
        assert!(
            grant
                .settle(async { rows.append(spent_row(1)).await })
                .await
                .is_err()
        );
        rows.fail.store(false, Ordering::SeqCst);
        // Still the same process: it is live, its hold is its own.
        let next = fund(Some(1.0), &rows, Some(dir.path()));
        assert!(
            next.admit(Box::new(proto("m")), 1, 0)
                .await
                .unwrap()
                .is_some()
        );
        assert!(rows.rows.lock().is_empty(), "a live hold was reconciled");
        let files = intent_files(dir.path());
        assert_eq!(files.len(), 2);
        // A hold of a live foreign process is left alone too.
        #[cfg(unix)]
        {
            for file in &files {
                made_by(file, std::os::unix::process::parent_id());
            }
            let other = fund(Some(1.0), &rows, Some(dir.path()));
            other.admit(Box::new(proto("m")), 1, 0).await.unwrap();
            assert!(rows.rows.lock().is_empty());
        }
        // The restart: their owner is gone.
        for file in &files {
            made_by(file, dead_pid());
        }
        let restarted = fund(Some(1.0), &rows, Some(dir.path()));
        // 400k (the failed attempt) + 1 (the first new hold's own intent) are owed; the
        // admission's own new hold is this process's and stays.
        assert_eq!(
            restarted
                .admit(Box::new(proto("m")), 700_000, 0)
                .await
                .err(),
            Some(DailyStop::Reached),
            "400_001 owed + 700_000 does not fit"
        );
        assert_eq!(rows.rows.lock().len(), 2, "one conservative row each");
        assert_eq!(rows.rows.lock()[0].usage.tokens_in, 400_000);
        assert_eq!(
            rows.rows.lock()[0].provenance,
            Some(UsageProvenance::Unknown)
        );
        assert_eq!(
            intent_files(dir.path()).len(),
            1,
            "only this process's own live hold remains"
        );
        // Idempotent: a later process finds nothing to write.
        let later = fund(Some(1.0), &rows, Some(dir.path()));
        later.admit(Box::new(proto("m")), 1, 0).await.unwrap();
        assert_eq!(rows.rows.lock().len(), 2);
    }

    #[tokio::test]
    async fn a_reconciled_row_is_not_written_twice_when_an_earlier_reconciliation_was_cut_off() {
        let rows = Arc::new(Rows::default());
        let dir = tempfile::tempdir().unwrap();
        let funding = fund(Some(1.0), &rows, Some(dir.path()));
        let grant = funding
            .admit(Box::new(proto("m")), 400_000, 0)
            .await
            .unwrap()
            .unwrap();
        drop(grant);
        let file = intent_files(dir.path()).remove(0);
        made_by(&file, dead_pid());
        // The row was appended before the process died, the file was not yet removed.
        let intent: Intent = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        rows.rows.lock().push(intent.entry);
        let restarted = fund(Some(1.0), &rows, Some(dir.path()));
        restarted.admit(Box::new(proto("m")), 1, 0).await.unwrap();
        assert_eq!(rows.rows.lock().len(), 1);
        assert!(!file.exists());
    }

    #[tokio::test]
    async fn a_day_already_at_the_cap_or_with_unpriced_rows_admits_nothing() {
        let rows = Arc::new(Rows::default());
        rows.rows.lock().push(spent_row(1_000_000));
        let funding = fund(Some(1.0), &rows, None);
        assert_eq!(
            funding.admit(Box::new(proto("m")), 0, 0).await.err(),
            Some(DailyStop::Reached)
        );
        let rows = Arc::new(Rows::default());
        let mut unpriced = spent_row(5);
        unpriced.model = "mystery".into();
        rows.rows.lock().push(unpriced);
        assert_eq!(
            fund(Some(1.0), &rows, None)
                .admit(Box::new(proto("m")), 1, 0)
                .await
                .err(),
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
