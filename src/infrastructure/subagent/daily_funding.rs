//! Story 26.11 (AC5): every provider attempt of a capped daemon, its own and its workers',
//! reserved against the daily spend cap.
//!
//! The daily cap (`[budget] daily_limit_usd`) is judged against the usage ledger: the rows of
//! today, priced. Each attempt a daemon dispatches appends one row to that ledger. This module
//! adds only what the ledger cannot say by itself: the attempts that are in flight, of this daemon
//! and of every other daemon that shares the data directory. Each attempt *holds* its worst case
//! (the same bound a per-child allowance reserves) from before the request is sent until its row
//! is in the ledger.
//!
//! The hold is a file. `usage-holds/<id>.json` holds the attempt's conservative row (its worst
//! case as counters, provenance `unknown`) and its cost; it is fsynced before the request is sent
//! and removed by the attempt's own row. Admission, under one advisory lock on the directory,
//! sums today's ledger and every hold there, whoever made it, so the total can never pass the cap.
//! A daemon keeps a second lock, on its own `<owner>.owner` file, for as long as it runs; a hold
//! whose owner file can be locked belongs to a dead daemon and is turned into its conservative row
//! by the next admission, unless the attempt's own row is already in the ledger. An attempt's row
//! carries the hold's identity (its timestamp, provider entry and session, and the child it
//! belongs to), so the two are never counted twice.
//!
//! Unknown cost is never zero: an attempt whose usage was not proved is written with its worst
//! case as the counters.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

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
    /// Today's spend cannot be established: an unreadable ledger or holds directory, rows
    /// without a price, or a hold that cannot be made durable.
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

/// The daily cap's reservations of one daemon.
pub struct DailyFunding {
    config: Arc<arc_swap::ArcSwap<AppConfig>>,
    ledger: Arc<dyn UsageLedgerPort>,
    /// `usage-holds` of the data directory, shared by every daemon that uses it.
    dir: PathBuf,
    /// Orders this process's admissions and settlements (the directory lock orders processes).
    turn: tokio::sync::Mutex<()>,
    /// This daemon's identity and its lifelong lock; made by the first admission.
    owner: tokio::sync::OnceCell<Owner>,
    /// The last timestamp given to a hold: each is unique, so a row can carry it as identity.
    last_stamp: AtomicI64,
    seq: AtomicU64,
}

struct Owner {
    token: String,
    /// Held until the process ends: while it is, this daemon's holds are live.
    _lock: std::fs::File,
}

/// One admitted attempt's hold. Dropping it keeps the hold (the attempt's cost is then
/// unknown); only [`DailyGrant::release`] and a written row give it back.
#[must_use = "a dropped grant keeps its hold until the daemon ends"]
pub struct DailyGrant {
    funding: Arc<DailyFunding>,
    worst: TokenUsage,
    path: PathBuf,
    timestamp_ms: i64,
    provider_id: String,
}

impl std::fmt::Debug for DailyGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DailyGrant")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// The durable form of a hold.
#[derive(serde::Serialize, serde::Deserialize)]
struct Intent {
    owner: String,
    micros: u64,
    /// The conservative row. Its timestamp, provider entry, session and child are the attempt's
    /// identity, carried by the row that replaces it.
    entry: UsageLedgerEntry,
}

/// Whether `a` and `b` are rows of one attempt: a hold's identity, whatever was counted.
fn same_attempt(a: &UsageLedgerEntry, b: &UsageLedgerEntry) -> bool {
    a.timestamp_ms == b.timestamp_ms
        && a.session_id == b.session_id
        && a.provider_id == b.provider_id
        && a.child == b.child
}

#[cfg(unix)]
mod flock {
    use std::os::fd::AsRawFd as _;

    pub(super) enum Taken {
        Yes,
        Busy,
    }

    /// Lock `file` for this open file description: the kernel drops it when the last descriptor
    /// closes, so a dead process holds nothing.
    pub(super) fn lock(file: &std::fs::File, wait: bool) -> std::io::Result<Taken> {
        let how = if wait {
            libc::LOCK_EX
        } else {
            libc::LOCK_EX | libc::LOCK_NB
        };
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), how) } == 0 {
                return Ok(Taken::Yes);
            }
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => {}
                Some(libc::EWOULDBLOCK) => return Ok(Taken::Busy),
                _ => return Err(error),
            }
        }
    }
}

#[cfg(not(unix))]
mod flock {
    pub(super) enum Taken {
        Yes,
        Busy,
    }
    pub(super) fn lock(_: &std::fs::File, _: bool) -> std::io::Result<Taken> {
        Err(std::io::Error::other("file locks need a unix host"))
    }
}

fn open_lock_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

impl DailyFunding {
    #[must_use]
    pub fn new(
        config: Arc<arc_swap::ArcSwap<AppConfig>>,
        ledger: Arc<dyn UsageLedgerPort>,
        dir: PathBuf,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            ledger,
            dir,
            turn: tokio::sync::Mutex::new(()),
            owner: tokio::sync::OnceCell::new(),
            last_stamp: AtomicI64::new(0),
            seq: AtomicU64::new(0),
        })
    }

    /// Micro-dollars held by every hold in the directory (tests).
    /// Micro-dollars held by every hold in the directory (tests).
    #[cfg(test)]
    pub(crate) fn held_micros(&self) -> u64 {
        std::fs::read_dir(&self.dir)
            .map(|files| {
                files
                    .flatten()
                    .filter(|file| file.path().extension().is_some_and(|ext| ext == "json"))
                    .filter_map(|file| std::fs::read(file.path()).ok())
                    .filter_map(|body| serde_json::from_slice::<Intent>(&body).ok())
                    .map(|intent| intent.micros)
                    .sum()
            })
            .unwrap_or(0)
    }

    /// The advisory lock of the whole directory, waited for off the async threads.
    async fn lock_dir(&self) -> Result<std::fs::File, ()> {
        let dir = self.dir.clone();
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&dir)?;
            let file = open_lock_file(&dir.join(".lock"))?;
            flock::lock(&file, true)?;
            Ok::<_, std::io::Error>(file)
        })
        .await
        .map_err(|_| ())?
        .map_err(|error| {
            tracing::warn!(%error, "daily cap: the holds directory could not be locked");
        })
    }

    /// This daemon's identity, with its lifelong lock taken on first use.
    async fn owner(&self) -> Result<&Owner, ()> {
        self.owner
            .get_or_try_init(|| async {
                let dir = self.dir.clone();
                tokio::task::spawn_blocking(move || {
                    let token = random_token();
                    let file = open_lock_file(&dir.join(format!("{token}.owner")))?;
                    match flock::lock(&file, false)? {
                        flock::Taken::Yes => Ok(Owner { token, _lock: file }),
                        flock::Taken::Busy => Err(std::io::Error::other("owner lock is taken")),
                    }
                })
                .await
                .map_err(|_| ())?
                .map_err(|error: std::io::Error| {
                    tracing::warn!(%error, "daily cap: the daemon's own lock could not be taken");
                })
            })
            .await
    }

    /// With the directory locked: turn the holds of dead daemons into their rows, and sum the
    /// holds of live ones. An incomplete scan is an error, never a smaller sum.
    async fn settle_the_dead_and_sum_the_living(&self, own: &str) -> Result<u64, ()> {
        let mut files = tokio::fs::read_dir(&self.dir).await.map_err(|_| ())?;
        let mut liveness: std::collections::HashMap<String, bool> =
            std::collections::HashMap::new();
        // Owner files this scan found unlocked: their daemons are gone.
        let mut dead_files: Vec<(PathBuf, std::fs::File)> = Vec::new();
        let mut holds: Vec<(PathBuf, Intent)> = Vec::new();
        let mut owners: Vec<String> = Vec::new();
        while let Some(file) = files.next_entry().await.map_err(|_| ())? {
            let path = file.path();
            match path.extension().and_then(|ext| ext.to_str()) {
                Some("json") => {
                    let body = tokio::fs::read(&path).await.map_err(|_| ())?;
                    let intent: Intent = serde_json::from_slice(&body).map_err(|error| {
                        tracing::warn!(%error, path = %path.display(), "daily cap: a hold is unreadable");
                    })?;
                    holds.push((path, intent));
                }
                Some("owner") => owners.push(
                    path.file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap_or_default()
                        .to_owned(),
                ),
                _ => {}
            }
        }
        for token in owners
            .iter()
            .map(String::as_str)
            .chain(holds.iter().map(|(_, intent)| intent.owner.as_str()))
        {
            if token == own || liveness.contains_key(token) {
                continue;
            }
            let path = self.dir.join(format!("{token}.owner"));
            let live = match open_lock_file(&path) {
                Ok(file) => match flock::lock(&file, false).map_err(|_| ())? {
                    flock::Taken::Busy => true,
                    flock::Taken::Yes => {
                        dead_files.push((path, file));
                        false
                    }
                },
                Err(error) => {
                    tracing::warn!(%error, "daily cap: an owner lock is unreadable");
                    return Err(());
                }
            };
            liveness.insert(token.to_owned(), live);
        }
        let mut live_micros = 0u64;
        for (path, intent) in holds {
            if intent.owner == own || liveness.get(&intent.owner).copied().unwrap_or(true) {
                live_micros = live_micros.saturating_add(intent.micros);
                continue;
            }
            // Its daemon is gone. Its row may have been written before it died.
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
                .any(|row| same_attempt(row, &intent.entry));
            if !present {
                self.ledger.append(intent.entry).await.map_err(|error| {
                    tracing::warn!(%error, "daily cap: a hold could not be written to the ledger");
                })?;
            }
            tokio::fs::remove_file(&path).await.map_err(|_| ())?;
        }
        for (path, file) in dead_files {
            // Still locked by this scan, so no one else has taken it over.
            let _ = tokio::fs::remove_file(&path).await;
            drop(file);
        }
        Ok(live_micros)
    }

    async fn write_hold(
        &self,
        owner: &str,
        micros: u64,
        entry: &UsageLedgerEntry,
    ) -> Result<PathBuf, ()> {
        let name = format!(
            "{}-{}.json",
            entry.timestamp_ms,
            self.seq.fetch_add(1, Ordering::SeqCst)
        );
        let path = self.dir.join(&name);
        let temporary = self.dir.join(format!("{name}.tmp"));
        let body = serde_json::to_vec(&Intent {
            owner: owner.to_owned(),
            micros,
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
        tokio::fs::File::open(&self.dir)
            .await
            .map_err(|_| ())?
            .sync_all()
            .await
            .map_err(|_| ())?;
        Ok(path)
    }

    /// Hold the worst case of one attempt shaped like `proto` (its serving route, session and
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

        let unverifiable = |()| DailyStop::Unverifiable;
        let _turn = self.turn.lock().await;
        let _dir = self.lock_dir().await.map_err(unverifiable)?;
        let owner = self.owner().await.map_err(unverifiable)?;
        // Holds first, then the ledger: a row written in between is counted twice for a moment
        // (a refusal that is too early), never missed. Dead daemons' holds become rows here.
        let held = self
            .settle_the_dead_and_sum_the_living(&owner.token)
            .await
            .map_err(unverifiable)?;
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
        let mut conservative = *proto;
        let now = chrono::Utc::now().timestamp_millis();
        let before = self
            .last_stamp
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |last| {
                Some(now.max(last + 1))
            })
            .unwrap_or(0);
        conservative.timestamp_ms = now.max(before + 1);
        conservative.usage = TokenUsage {
            parent_ctx: conservative.usage.parent_ctx,
            ..worst.clone()
        };
        conservative.provenance = Some(UsageProvenance::Unknown);
        // Durable before it counts: a hold that cannot be made durable is no hold.
        let path = self
            .write_hold(&owner.token, micros, &conservative)
            .await
            .map_err(unverifiable)?;
        Ok(Some(DailyGrant {
            funding: Arc::clone(self),
            worst,
            path,
            timestamp_ms: conservative.timestamp_ms,
            provider_id: conservative.provider_id,
        }))
    }
}

/// A fresh identity for one daemon's lifelong lock.
fn random_token() -> String {
    use rand_core::{OsRng, RngCore as _};
    let mut bytes = [0u8; 12];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl DailyGrant {
    fn discard(&self) {
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "daily cap: a settled hold could not be removed");
        }
    }

    /// The attempt was never sent: give the hold back.
    pub fn release(self) {
        self.discard();
    }

    /// The counters an attempt of unproved usage is written with: its worst case, so the row
    /// that replaces the hold costs what the hold did.
    #[must_use]
    pub fn worst_case_usage(&self) -> &TokenUsage {
        &self.worst
    }

    /// Give `entry` the hold's identity. The attempt's row must be written through this, so the
    /// row and the hold are one attempt to everyone who reads them.
    pub fn stamp(&self, entry: &mut UsageLedgerEntry) {
        entry.timestamp_ms = self.timestamp_ms;
        entry.provider_id.clone_from(&self.provider_id);
    }

    /// Write the attempt's row with `append`, and only if it was written forget the hold.
    /// Serialised with admissions, so none sees the row and the hold together or neither.
    pub async fn settle<E>(self, append: impl Future<Output = Result<(), E>>) -> Result<(), E> {
        let _turn = self.funding.turn.lock().await;
        // Without the lock the worst case is a moment of double counting, never a lost hold.
        let _dir = self.funding.lock_dir().await.ok();
        let written = append.await;
        if written.is_ok() {
            self.discard();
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
    fn fund(limit: Option<f64>, rows: &Arc<Rows>, dir: &Path) -> Arc<DailyFunding> {
        let mut config = AppConfig::default();
        config.pricing = pricing("m", 1.0, 0.0, 0.0, Some(0.0));
        config.budget.daily_limit_usd = limit;
        DailyFunding::new(
            Arc::new(arc_swap::ArcSwap::from_pointee(config)),
            rows.clone(),
            dir.to_path_buf(),
        )
    }

    fn proto(model: &str) -> Box<UsageLedgerEntry> {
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
        Box::new(row)
    }

    fn spent_row(micros: u32) -> UsageLedgerEntry {
        let mut row = *proto("m");
        row.usage.tokens_in = micros;
        row.provenance = Some(UsageProvenance::Observed);
        row
    }

    fn hold_files(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .map(|files| {
                files
                    .flatten()
                    .filter(|file| file.path().extension().is_some_and(|ext| ext == "json"))
                    .count()
            })
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn without_a_cap_nothing_is_held_and_an_unpriced_route_is_refused_under_one() {
        let rows = Arc::new(Rows::default());
        let dir = tempfile::tempdir().unwrap();
        let holds = dir.path().join("holds");
        assert!(
            fund(None, &rows, &holds)
                .admit(proto("m"), 10, 10)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!holds.exists(), "an uncapped daemon made a directory");
        let capped = fund(Some(1.0), &rows, &holds);
        assert_eq!(
            capped.admit(proto("other"), 1, 1).await.err(),
            Some(DailyStop::Unpriced)
        );
        assert_eq!(capped.held_micros(), 0);
    }

    #[tokio::test]
    async fn a_model_only_tariff_shared_by_two_entries_is_refused_before_the_first_send() {
        let rows = Arc::new(Rows::default());
        let dir = tempfile::tempdir().unwrap();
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
        let funding = DailyFunding::new(config.clone(), rows.clone(), dir.path().to_path_buf());
        assert_eq!(
            funding.admit(proto("m"), 1, 0).await.err(),
            Some(DailyStop::Ambiguous),
            "no row exists yet, and the route is already ambiguous"
        );
        // A tariff of the serving pair itself prices it.
        let mut with_pair = (**config.load()).clone();
        with_pair.pricing.insert(
            "p/m".into(),
            PricingConfig {
                input_per_million: 1.0,
                output_per_million: 0.0,
                cache_creation_per_million: Some(0.0),
                cache_read_per_million: Some(0.0),
                reasoning_per_million: None,
            },
        );
        config.store(Arc::new(with_pair));
        assert!(funding.admit(proto("m"), 1, 0).await.unwrap().is_some());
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
        let dir = tempfile::tempdir().unwrap();
        // 700_000 left: one of the two 400_000 holds fits.
        let funding = fund(Some(1.0), &rows, dir.path());
        let first = tokio::spawn({
            let funding = funding.clone();
            async move { funding.admit(proto("m"), 400_000, 0).await }
        });
        entered.notified().await;
        let second = tokio::spawn({
            let funding = funding.clone();
            async move { funding.admit(proto("m"), 400_000, 0).await }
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
        let dir = tempfile::tempdir().unwrap();
        let funding = fund(Some(1.0), &rows, dir.path());
        let attempts = (0..8).map(|_| {
            let funding = funding.clone();
            tokio::spawn(async move { funding.admit(proto("m"), 300_000, 0).await })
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

    /// Two daemons, one data directory: each would see the whole remainder to itself if it only
    /// counted its own holds.
    #[tokio::test]
    async fn daemons_sharing_a_data_directory_cannot_spend_the_same_remainder() {
        let rows = Arc::new(Rows::default());
        let dir = tempfile::tempdir().unwrap();
        let a = fund(Some(1.0), &rows, dir.path());
        let b = fund(Some(1.0), &rows, dir.path());
        let held_by_a = a.admit(proto("m"), 800_000, 0).await.unwrap().unwrap();
        assert_eq!(
            b.admit(proto("m"), 800_000, 0).await.err(),
            Some(DailyStop::Reached),
            "the other daemon's live hold counts"
        );
        assert!(b.admit(proto("m"), 200_000, 0).await.unwrap().is_some());
        // A's request ends; its row replaces its hold, and B sees that row instead.
        let mut row = spent_row(500_000);
        held_by_a.stamp(&mut row);
        held_by_a
            .settle(async { rows.append(row).await })
            .await
            .unwrap();
        assert_eq!(
            b.admit(proto("m"), 400_000, 0).await.err(),
            Some(DailyStop::Reached),
            "500k spent + B's own 200k held + 400k"
        );
        assert!(b.admit(proto("m"), 300_000, 0).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_hold_is_given_back_by_its_row_or_a_release_and_never_by_a_failed_write() {
        let rows = Arc::new(Rows::default());
        let dir = tempfile::tempdir().unwrap();
        let funding = fund(Some(1.0), &rows, dir.path());
        let sent = funding
            .admit(proto("m"), 400_000, 0)
            .await
            .unwrap()
            .unwrap();
        let unsent = funding
            .admit(proto("m"), 400_000, 0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(funding.held_micros(), 800_000);
        assert_eq!(hold_files(dir.path()), 2, "each hold is durable");
        // Never sent: nothing was spent, and nothing is owed.
        unsent.release();
        assert_eq!(funding.held_micros(), 400_000);
        // The row could not be written: the hold stays.
        rows.fail.store(true, Ordering::SeqCst);
        let failed = sent.settle(async { rows.append(spent_row(1)).await }).await;
        assert!(failed.is_err());
        assert_eq!(funding.held_micros(), 400_000);
        // Written: the row replaces the hold, once.
        rows.fail.store(false, Ordering::SeqCst);
        let again = funding
            .admit(proto("m"), 100_000, 0)
            .await
            .unwrap()
            .unwrap();
        again
            .settle(async { rows.append(spent_row(90_000)).await })
            .await
            .unwrap();
        assert_eq!(funding.held_micros(), 400_000);
        assert_eq!(
            funding.admit(proto("m"), 600_000, 0).await.err(),
            Some(DailyStop::Reached),
            "90k spent + 400k still held + 600k does not fit"
        );
        assert!(funding.admit(proto("m"), 510_000, 0).await.is_ok());
    }

    /// A daemon that ends with a hold (a failed append, a kill with the request in flight) is
    /// found dead by its lock; its hold becomes its one conservative row on the next admission,
    /// and a live daemon's is never touched.
    #[tokio::test]
    async fn a_dead_daemons_hold_becomes_one_conservative_row_and_a_live_ones_is_left() {
        let rows = Arc::new(Rows::default());
        let dir = tempfile::tempdir().unwrap();
        let dead = fund(Some(1.0), &rows, dir.path());
        let grant = dead.admit(proto("m"), 400_000, 0).await.unwrap().unwrap();
        let live = fund(Some(1.0), &rows, dir.path());
        assert!(live.admit(proto("m"), 1, 0).await.unwrap().is_some());
        assert!(rows.rows.lock().is_empty(), "a live hold was reconciled");
        // The first daemon ends (its lock goes with it); its grant was never settled.
        drop(grant);
        drop(dead);
        assert_eq!(
            live.admit(proto("m"), 700_000, 0).await.err(),
            Some(DailyStop::Reached),
            "400_001 owed + 700_000 does not fit"
        );
        let written = rows.rows.lock().clone();
        assert_eq!(written.len(), 1, "one conservative row");
        assert_eq!(written[0].usage.tokens_in, 400_000);
        assert_eq!(written[0].provenance, Some(UsageProvenance::Unknown));
        // Idempotent: nothing more to write, and the dead daemon's files are gone.
        live.admit(proto("m"), 1, 0).await.unwrap();
        assert_eq!(rows.rows.lock().len(), 1);
        assert_eq!(
            hold_files(dir.path()),
            2,
            "only the live daemon's own holds remain"
        );
    }

    /// The attempt's own row was written and its hold not yet removed when the daemon died: the
    /// row carries the hold's identity, so reconciliation finds it and adds nothing.
    #[tokio::test]
    async fn a_settled_attempts_hold_never_adds_a_second_row() {
        let rows = Arc::new(Rows::default());
        let dir = tempfile::tempdir().unwrap();
        let first = fund(Some(1.0), &rows, dir.path());
        let grant = first.admit(proto("m"), 400_000, 0).await.unwrap().unwrap();
        // Written as the ordinary path writes it: its own counters and settlement time.
        let mut row = spent_row(123);
        row.timestamp_ms += 5_000;
        grant.stamp(&mut row);
        rows.append(row).await.unwrap();
        drop(grant);
        drop(first);
        let next = fund(Some(1.0), &rows, dir.path());
        next.admit(proto("m"), 1, 0).await.unwrap();
        assert_eq!(
            rows.rows.lock().len(),
            1,
            "a settled attempt was counted twice"
        );
    }

    /// A hold that cannot be read, or a directory that cannot be listed, is not a smaller sum.
    #[tokio::test]
    async fn an_unreadable_hold_refuses_every_admission_not_only_the_first() {
        let rows = Arc::new(Rows::default());
        let dir = tempfile::tempdir().unwrap();
        let funding = fund(Some(1.0), &rows, dir.path());
        assert!(funding.admit(proto("m"), 1, 0).await.unwrap().is_some());
        std::fs::write(dir.path().join("torn.json"), b"{").unwrap();
        for _ in 0..2 {
            assert_eq!(
                funding.admit(proto("m"), 1, 0).await.err(),
                Some(DailyStop::Unverifiable)
            );
        }
    }

    #[tokio::test]
    async fn every_hold_has_an_identity_of_its_own() {
        let rows = Arc::new(Rows::default());
        let dir = tempfile::tempdir().unwrap();
        let funding = fund(Some(1.0), &rows, dir.path());
        let mut stamps = std::collections::BTreeSet::new();
        for _ in 0..5 {
            let grant = funding.admit(proto("m"), 1, 0).await.unwrap().unwrap();
            let mut row = spent_row(1);
            grant.stamp(&mut row);
            assert!(
                stamps.insert(row.timestamp_ms),
                "a timestamp was given twice"
            );
        }
    }

    #[tokio::test]
    async fn a_day_already_at_the_cap_or_with_unpriced_rows_admits_nothing() {
        let rows = Arc::new(Rows::default());
        rows.rows.lock().push(spent_row(1_000_000));
        let dir = tempfile::tempdir().unwrap();
        let funding = fund(Some(1.0), &rows, dir.path());
        assert_eq!(
            funding.admit(proto("m"), 0, 0).await.err(),
            Some(DailyStop::Reached)
        );
        let rows = Arc::new(Rows::default());
        let mut unpriced = spent_row(5);
        unpriced.model = "mystery".into();
        rows.rows.lock().push(unpriced);
        assert_eq!(
            fund(Some(1.0), &rows, dir.path())
                .admit(proto("m"), 1, 0)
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
