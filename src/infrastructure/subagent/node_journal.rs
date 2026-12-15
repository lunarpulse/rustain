//! Durable single-writer JSONL journal for one orchestration room.

use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};

#[cfg(any(test, feature = "test-instrumentation"))]
static NODE_JOURNAL_LOAD_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
use thiserror::Error;

use crate::domain::models::{
    AgentId, JournalEntry, JournalRecord, JournaledTerminalCheckpoint, NODE_JOURNAL_SCHEMA_VERSION,
    NodeCheckpoint, OrchestrationRoom, OrchestrationRoomId, RoomEvent,
};

#[cfg(feature = "session-visit")]
#[path = "visit_index.rs"]
mod visit_index;
#[cfg(feature = "local-engage")]
pub(super) use visit_index::{EngageRow, TurnRow};
#[cfg(feature = "session-visit")]
use visit_index::{Index, IndexedRevision};
#[cfg(feature = "session-visit")]
pub(super) use visit_index::{LinkRow, VisitRows};
#[cfg(feature = "session-visit")]
/// Recovery work per changed journal revision, not a durable storage quota.
pub(super) const MAX_VISIT_JOURNAL_BYTES: usize = 64 * 1024 * 1024;

/// Append-only journal for one orchestration room.
///
/// Appends are serialized both in-process (the async guard) and across
/// processes (an OS advisory `flock` covering the whole read-tail → repair →
/// append → fsync critical section). Ordinary writes read the canonical tail.
/// Indexed Visit writes reuse its sequence only after revalidating the file
/// revision under that same lock, so two writers cannot allocate the same `seq`.
pub struct NodeJournal {
    path: PathBuf,
    lock_path: PathBuf,
    room_id: OrchestrationRoomId,
    /// In-process serialization; cross-process safety is the file `flock`.
    append_guard: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Test oracle for the Visit projection's blocking worker (see [`ProjectionProbe`]).
    #[cfg(all(test, feature = "session-visit"))]
    projection_probe: std::sync::Arc<ProjectionProbe>,
    #[cfg(feature = "session-visit")]
    visit_index: std::sync::Arc<tokio::sync::Mutex<Option<IndexedRevision>>>,
    /// Story 18.2 (AC2, P-2). The sole source of `JournalEntry::
    /// recorded_at_ms`. Each append reads the wall clock once inside the
    /// critical section, then clamps it to the last durable nonlegacy stamp.
    /// Emitters never supply a timestamp, so correct writers cannot persist a
    /// descending nonlegacy time while `seq` advances.
    clock: std::sync::Arc<dyn crate::domain::clock::Clock>,
    /// Story 18.2 structural ratchet — see [`NodeJournal::stamp_reads`].
    #[cfg(any(test, feature = "test-instrumentation"))]
    stamp_reads: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

/// Test oracle for the Visit projection's blocking worker: how many hold it now, the most that
/// ever did, and a wakeup when one ends (its descriptors and admission are released with it).
#[cfg(all(test, feature = "session-visit"))]
#[derive(Default)]
pub(crate) struct ProjectionProbe {
    pub(crate) live: std::sync::atomic::AtomicUsize,
    pub(crate) max: std::sync::atomic::AtomicUsize,
    pub(crate) ended: tokio::sync::Notify,
}

#[cfg(all(test, feature = "session-visit"))]
impl ProjectionProbe {
    fn enter(probe: std::sync::Arc<Self>) -> ProjectionRunning {
        use std::sync::atomic::Ordering;
        let live = probe.live.fetch_add(1, Ordering::SeqCst) + 1;
        probe.max.fetch_max(live, Ordering::SeqCst);
        ProjectionRunning(probe)
    }
}

/// Marks one blocking projection as live until it is dropped (after the worker's descriptors).
#[cfg(all(test, feature = "session-visit"))]
struct ProjectionRunning(std::sync::Arc<ProjectionProbe>);

#[cfg(all(test, feature = "session-visit"))]
impl Drop for ProjectionRunning {
    fn drop(&mut self) {
        self.0
            .live
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        self.0.ended.notify_one();
    }
}

impl NodeJournal {
    /// Reset the process-local load counter used by the delivery-path ratchet.
    #[cfg(any(test, feature = "test-instrumentation"))]
    pub fn reset_load_count() {
        NODE_JOURNAL_LOAD_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);
    }

    /// Number of [`NodeJournal::load`] calls since the latest reset.
    #[cfg(any(test, feature = "test-instrumentation"))]
    #[must_use]
    pub fn load_count() -> usize {
        NODE_JOURNAL_LOAD_COUNT.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Open the workspace's durable orchestration room. The deterministic
    /// workspace-derived id lets the singleton process find the same ordered
    /// log after a crash without a second mutable pointer file.
    pub async fn open_workspace(workspace: &Path) -> Result<Self, JournalError> {
        let room_id = OrchestrationRoomId::parse(format!(
            "room-{}",
            crate::infrastructure::paths::workspace_hash(workspace)
        ))
        .expect("workspace hash produces a valid room id");
        Self::open(workspace, room_id).await
    }

    pub async fn open(
        workspace: &Path,
        room_id: OrchestrationRoomId,
    ) -> Result<Self, JournalError> {
        let directory = workspace.join(".rustain").join("rooms");
        let path = directory.join(format!("{}.jsonl", room_id.as_str()));
        let lock_path = directory.join(format!("{}.lock", room_id.as_str()));

        // Create the dir + journal file and make the new directory entry itself
        // durable: without a parent-directory fsync a power loss right after the
        // first checkpoint's `sync_all` can still lose the file entry, taking
        // the "durable" checkpoint with it.
        let create_dir = directory.clone();
        let create_path = path.clone();
        tokio::task::spawn_blocking(move || -> Result<(), JournalError> {
            std::fs::create_dir_all(&create_dir)?;
            drop(open_or_create_append(&create_path)?);
            sync_directory(&create_dir)?;
            Ok(())
        })
        .await
        .expect("journal open task panicked")?;

        Ok(Self {
            path,
            lock_path,
            room_id,
            append_guard: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(all(test, feature = "session-visit"))]
            projection_probe: Default::default(),
            #[cfg(feature = "session-visit")]
            visit_index: Default::default(),
            clock: std::sync::Arc::new(crate::domain::clock::SystemClock::default()),
            #[cfg(any(test, feature = "test-instrumentation"))]
            stamp_reads: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }

    /// Replace the wall clock used to stamp `recorded_at_ms`.
    ///
    /// Builder rather than an `open` parameter: production always wants
    /// `SystemClock`, and threading a clock argument through 60-odd call sites
    /// to serve determinism in a handful of tests buys nothing. Follows the
    /// `NodeTree::with_journal` / `with_host_binding` convention.
    #[must_use]
    pub fn with_clock(mut self, clock: std::sync::Arc<dyn crate::domain::clock::Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn append_checkpoint(
        &self,
        checkpoint: NodeCheckpoint,
    ) -> Result<JournalEntry, JournalError> {
        self.append(JournalRecord::Checkpoint(checkpoint)).await
    }

    pub async fn append_room(&self, event: RoomEvent) -> Result<JournalEntry, JournalError> {
        self.append(JournalRecord::Room(event)).await
    }

    #[cfg(feature = "session-visit")]
    pub(crate) async fn append_room_bounded(
        &self,
        event: RoomEvent,
        max_bytes: usize,
    ) -> Result<JournalEntry, JournalError> {
        self.append_record_bounded(JournalRecord::Room(event), max_bytes)
            .await
    }

    /// Admit a `MustReport` obligation through the bounded, indexed append: it never reads
    /// the whole journal and refuses (writing nothing) when the row would pass `max_bytes`
    /// or the Visit scan budget. Only the operator handoff uses it.
    #[cfg(feature = "local-engage")]
    pub(super) async fn append_obligation_accepted_bounded(
        &self,
        node: AgentId,
        correlation_id: crate::domain::models::CorrelationId,
        max_bytes: usize,
    ) -> Result<JournalEntry, JournalError> {
        self.append_record_bounded(
            JournalRecord::ObligationAccepted {
                node,
                correlation_id,
            },
            max_bytes,
        )
        .await
    }

    /// The bounded counterpart of [`Self::append_obligation_discharged`] for the same path.
    #[cfg(feature = "local-engage")]
    pub(super) async fn append_obligation_discharged_bounded(
        &self,
        node: AgentId,
        correlation_id: crate::domain::models::CorrelationId,
        max_bytes: usize,
    ) -> Result<JournalEntry, JournalError> {
        self.append_record_bounded(
            JournalRecord::ObligationDischarged {
                node,
                correlation_id,
            },
            max_bytes,
        )
        .await
    }

    /// A taint checkpoint through the bounded, indexed append (refused, writing nothing,
    /// when it would pass `max_bytes`). Only the Engage ingest path uses it.
    #[cfg(feature = "local-engage")]
    pub(super) async fn append_checkpoint_bounded(
        &self,
        checkpoint: NodeCheckpoint,
        max_bytes: usize,
    ) -> Result<JournalEntry, JournalError> {
        self.append_record_bounded(JournalRecord::Checkpoint(checkpoint), max_bytes)
            .await
    }

    /// Append a room event only if `check` accepts the receipt rows of `correlation` and the
    /// turn rows of `attempt` as they are at the append boundary: the check runs under the
    /// same append and index locks and file lock, on the freshly validated projection and
    /// before anything is written. A rejected check writes nothing. Non-empty `companions`
    /// are written with the event as ONE atomic batch line (all or nothing).
    #[cfg(feature = "local-engage")]
    pub(super) async fn append_room_bounded_checked(
        &self,
        event: RoomEvent,
        companions: Vec<JournalRecord>,
        max_bytes: usize,
        correlation: crate::domain::models::CorrelationId,
        attempt: AgentId,
        check: impl FnOnce(&[EngageRow], &[TurnRow]) -> bool + Send + 'static,
    ) -> Result<JournalEntry, JournalError> {
        let record = if companions.is_empty() {
            JournalRecord::Room(event)
        } else {
            let mut records = Vec::with_capacity(1 + companions.len());
            records.push(JournalRecord::Room(event));
            records.extend(companions);
            JournalRecord::Batch(records)
        };
        self.append_record_bounded_with(record, max_bytes, move |index| {
            check(
                &index.engagements(&correlation),
                &index.attempt_turns(&attempt),
            )
        })
        .await
    }

    #[cfg(feature = "session-visit")]
    async fn append_record_bounded(
        &self,
        record: JournalRecord,
        max_bytes: usize,
    ) -> Result<JournalEntry, JournalError> {
        self.append_record_bounded_with(record, max_bytes, |_| true)
            .await
    }

    #[cfg(feature = "session-visit")]
    async fn append_record_bounded_with(
        &self,
        record: JournalRecord,
        max_bytes: usize,
        check: impl FnOnce(&Index) -> bool + Send + 'static,
    ) -> Result<JournalEntry, JournalError> {
        // A caller that holds a tree-wide guard across this append asks for a non-blocking one:
        // it never waits for another writer or the file lock (`WouldBlock`, nothing written).
        let nonblocking = NONBLOCKING_APPEND.try_with(|on| *on).unwrap_or(false);
        let _guard = if nonblocking {
            self.append_guard.try_lock().map_err(|_| {
                JournalError::Io(std::io::Error::from(std::io::ErrorKind::WouldBlock))
            })?
        } else {
            self.append_guard.lock().await
        };
        // Lock order is always `append_guard` -> `visit_index`.
        let mut index = std::sync::Arc::clone(&self.visit_index).lock_owned().await;
        let path = self.path.clone();
        let lock_path = self.lock_path.clone();
        let clock = self.clock.clone();
        #[cfg(any(test, feature = "test-instrumentation"))]
        let stamp_reads = self.stamp_reads.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = if nonblocking {
                FileLock::try_acquire_exclusive(&lock_path)?
            } else {
                FileLock::acquire_exclusive(&lock_path)?
            };
            // Test seam: a `<journal>.stall` sidecar models a slow disk; the write waits
            // here, holding the file lock, until it is removed.
            #[cfg(test)]
            while path.with_extension("stall").exists() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let mut options = std::fs::OpenOptions::new();
            options.read(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let file = options.open(&path)?;
            // `index` is the owned `visit_index` guard moved in above.
            let snapshot = IndexedRevision::rebuild_if_changed(&mut index, &file, &path)?;
            #[cfg(any(test, feature = "test-instrumentation"))]
            stamp_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if !check(snapshot.index()) {
                return Err(std::io::Error::other("engagement predecessor changed").into());
            }
            snapshot.append(&file, &path, record, max_bytes, clock.wall_now_ms())
        })
        .await
        .expect("Visit journal append task panicked")
    }

    #[cfg(feature = "session-visit")]
    async fn read_visit_projection<T: Send + 'static>(
        &self,
        file: std::fs::File,
        select: impl FnOnce(&Index) -> T + Send + 'static,
    ) -> Result<T, JournalError> {
        // The admission guard travels into the blocking step and is released only when that
        // step really ends. A cancelled caller (dropped await) therefore leaves at most one
        // blocked projection per journal: the next open waits for the guard, asynchronously
        // and cancellably, instead of starting a second thread that blocks in `flock` too.
        let admission = self.append_guard.clone().lock_owned().await;
        // Lock order is always `append_guard` -> `visit_index`. Every reader holds the admission
        // first, so the index lock is never contended while a blocked reader holds it.
        let mut index = std::sync::Arc::clone(&self.visit_index).lock_owned().await;
        let path = self.path.clone();
        let lock_path = self.lock_path.clone();
        #[cfg(all(test, feature = "session-visit"))]
        let probe = self.projection_probe.clone();
        tokio::task::spawn_blocking(move || {
            let _admission = admission;
            #[cfg(all(test, feature = "session-visit"))]
            let _running = ProjectionProbe::enter(probe);
            let file = file;
            let _lock = FileLock::acquire_existing_shared(&lock_path)?;
            // `index` is the owned `visit_index` guard moved in above.
            let snapshot = IndexedRevision::rebuild_if_changed(&mut index, &file, &path)?;
            Ok(select(snapshot.index()))
        })
        .await
        .expect("Visit projection task panicked")
    }

    /// The Visit projection oracle of this journal.
    #[cfg(all(test, feature = "session-visit"))]
    pub(crate) fn projection_probe(&self) -> std::sync::Arc<ProjectionProbe> {
        self.projection_probe.clone()
    }

    #[cfg(feature = "session-visit")]
    pub(super) async fn visit_links(
        &self,
        file: std::fs::File,
        root: String,
    ) -> Result<Vec<(LinkRow, bool)>, JournalError> {
        self.read_visit_projection(file, move |index| index.links(&root))
            .await
    }

    #[cfg(feature = "session-visit")]
    pub(super) async fn visit_rows(
        &self,
        file: std::fs::File,
        key: crate::domain::models::orchestration_room::MainVisitKey,
        turn_cap: usize,
    ) -> Result<Option<VisitRows>, JournalError> {
        self.read_visit_projection(file, move |index| index.select(&key, turn_cap))
            .await
    }

    /// Every receipt row of one correlation, in journal order (bounded Visit projection).
    #[cfg(feature = "local-engage")]
    pub(super) async fn engagement_rows(
        &self,
        file: std::fs::File,
        correlation: crate::domain::models::CorrelationId,
    ) -> Result<Vec<EngageRow>, JournalError> {
        self.read_visit_projection(file, move |index| index.engagements(&correlation))
            .await
    }

    /// The receipt rows of one correlation and the turn rows of one attempt, from one
    /// consistent revision of the projection.
    #[cfg(feature = "local-engage")]
    pub(super) async fn engagement_evidence(
        &self,
        file: std::fs::File,
        correlation: crate::domain::models::CorrelationId,
        attempt: AgentId,
    ) -> Result<(Vec<EngageRow>, Vec<TurnRow>), JournalError> {
        self.read_visit_projection(file, move |index| {
            (
                index.engagements(&correlation),
                index.attempt_turns(&attempt),
            )
        })
        .await
    }

    pub async fn append_alias(
        &self,
        node: AgentId,
        alias: String,
    ) -> Result<JournalEntry, JournalError> {
        self.append(JournalRecord::AliasBound { node, alias }).await
    }

    pub async fn append_successor(
        &self,
        predecessor: AgentId,
        successor: AgentId,
        alias: String,
    ) -> Result<JournalEntry, JournalError> {
        self.append(JournalRecord::Successor {
            predecessor,
            successor,
            alias,
        })
        .await
    }

    pub async fn append_obligation_accepted(
        &self,
        node: AgentId,
        correlation_id: crate::domain::models::CorrelationId,
    ) -> Result<JournalEntry, JournalError> {
        self.append(JournalRecord::ObligationAccepted {
            node,
            correlation_id,
        })
        .await
    }

    pub async fn append_obligation_discharged(
        &self,
        node: AgentId,
        correlation_id: crate::domain::models::CorrelationId,
    ) -> Result<JournalEntry, JournalError> {
        self.append(JournalRecord::ObligationDischarged {
            node,
            correlation_id,
        })
        .await
    }

    pub async fn append_obligation_violation(
        &self,
        node: AgentId,
        correlation_id: crate::domain::models::CorrelationId,
    ) -> Result<JournalEntry, JournalError> {
        self.append(JournalRecord::ObligationViolation {
            node,
            correlation_id,
        })
        .await
    }

    /// Record a hazard exactly once per node per waiting epoch. Returns the new
    /// entry, or `None` if a hazard for this `(node, waiting_since)` is already
    /// journaled (idempotent across re-evaluation and restart).
    pub async fn append_hazard_once(
        &self,
        node: AgentId,
        waiting_since: i64,
        dwell_ms: i64,
    ) -> Result<Option<JournalEntry>, JournalError> {
        let _guard = self.append_guard.lock().await;
        let path = self.path.clone();
        let lock_path = self.lock_path.clone();
        let clock = self.clock.clone();
        #[cfg(any(test, feature = "test-instrumentation"))]
        let stamp_reads = self.stamp_reads.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = FileLock::acquire_exclusive(&lock_path)?;
            let (entries, valid_len, file_len) = parse_journal(&path)?;
            let already = entries.iter().any(|entry| {
                matches!(
                    &entry.record,
                    JournalRecord::HazardRaised { node: n, waiting_since: w, .. }
                        if *n == node && *w == waiting_since
                )
            });
            if already {
                return Ok(None);
            }
            let recorded_at_ms = clamp_recorded_at_ms(&entries, clock.wall_now_ms());
            #[cfg(any(test, feature = "test-instrumentation"))]
            stamp_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let entry = append_records_locked(
                &path,
                &entries,
                valid_len,
                file_len,
                vec![JournalRecord::HazardRaised {
                    node,
                    waiting_since,
                    dwell_ms,
                }],
                recorded_at_ms,
            )?
            .pop();
            Ok(entry)
        })
        .await
        .expect("journal hazard task panicked")
    }

    /// Atomically claim an entire recovered park set under the journal's
    /// cross-process file lock. The operation is compare-and-append: every node
    /// must still be parked and have no unexpired claim owned by another
    /// process, otherwise nothing is written.
    pub async fn claim_parks(
        &self,
        nodes: &[AgentId],
        claim_id: AgentId,
        now_ms: i64,
        lease_duration_ms: i64,
    ) -> Result<bool, JournalError> {
        if nodes.is_empty() {
            return Ok(true);
        }
        let nodes = nodes.to_vec();
        let expires_at_ms = now_ms.saturating_add(lease_duration_ms.max(1));
        let _guard = self.append_guard.lock().await;
        let path = self.path.clone();
        let lock_path = self.lock_path.clone();
        let clock = self.clock.clone();
        #[cfg(any(test, feature = "test-instrumentation"))]
        let stamp_reads = self.stamp_reads.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = FileLock::acquire_exclusive(&lock_path)?;
            let (entries, valid_len, file_len) = parse_journal(&path)?;
            let flat = flatten_batches(entries.clone());
            let mut parked = std::collections::BTreeSet::<AgentId>::new();
            let mut claims = std::collections::BTreeMap::<AgentId, (AgentId, i64)>::new();
            for entry in flat {
                match entry.record {
                    JournalRecord::Parked { node, .. } => {
                        parked.insert(node.clone());
                        claims.remove(&node);
                    }
                    JournalRecord::Unparked { node } => {
                        parked.remove(&node);
                        claims.remove(&node);
                    }
                    JournalRecord::ParkClaimed {
                        node,
                        claim_id,
                        expires_at_ms,
                    } if parked.contains(&node) => {
                        claims.insert(node, (claim_id, expires_at_ms));
                    }
                    JournalRecord::ParkClaimReleased { node, claim_id } => {
                        if claims
                            .get(&node)
                            .is_some_and(|(owner, _)| *owner == claim_id)
                        {
                            claims.remove(&node);
                        }
                    }
                    _ => {}
                }
            }
            let unavailable = nodes.iter().any(|node| {
                !parked.contains(node)
                    || claims
                        .get(node)
                        .is_some_and(|(owner, expires)| *owner != claim_id && *expires > now_ms)
            });
            if unavailable {
                return Ok(false);
            }
            let records = nodes
                .into_iter()
                .filter(|node| {
                    !claims
                        .get(node)
                        .is_some_and(|(owner, expires)| *owner == claim_id && *expires > now_ms)
                })
                .map(|node| JournalRecord::ParkClaimed {
                    node,
                    claim_id: claim_id.clone(),
                    expires_at_ms,
                })
                .collect::<Vec<_>>();
            if !records.is_empty() {
                let recorded_at_ms = clamp_recorded_at_ms(&entries, clock.wall_now_ms());
                #[cfg(any(test, feature = "test-instrumentation"))]
                stamp_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                append_records_locked(
                    &path,
                    &entries,
                    valid_len,
                    file_len,
                    vec![JournalRecord::Batch(records)],
                    recorded_at_ms,
                )?;
            }
            Ok(true)
        })
        .await
        .expect("journal park-claim task panicked")
    }

    /// Release a failed resume attempt without consuming the parked records.
    /// A release is owner-qualified, so it cannot clear a newer claimant.
    pub async fn release_park_claims(
        &self,
        nodes: &[AgentId],
        claim_id: &AgentId,
    ) -> Result<(), JournalError> {
        if nodes.is_empty() {
            return Ok(());
        }
        self.append_atomic_batch(
            nodes
                .iter()
                .map(|node| JournalRecord::ParkClaimReleased {
                    node: node.clone(),
                    claim_id: claim_id.clone(),
                })
                .collect(),
        )
        .await
        .map(|_| ())
    }

    /// Journaled `MustReport` violations, in durable order.
    pub async fn obligation_violations(
        &self,
    ) -> Result<Vec<(AgentId, crate::domain::models::CorrelationId)>, JournalError> {
        Ok(self
            .load()
            .await?
            .into_iter()
            .filter_map(|entry| match entry.record {
                JournalRecord::ObligationViolation {
                    node,
                    correlation_id,
                } => Some((node, correlation_id)),
                _ => None,
            })
            .collect())
    }

    pub async fn append(&self, record: JournalRecord) -> Result<JournalEntry, JournalError> {
        self.append_batch(vec![record])
            .await?
            .pop()
            .ok_or(JournalError::EmptyBatch)
    }

    /// Append records under one ordering critical section and one durability
    /// sync. The `flock` guarantees the sequence re-derived from the tail is
    /// authoritative for the whole read-repair-append window.
    pub async fn append_batch(
        &self,
        records: Vec<JournalRecord>,
    ) -> Result<Vec<JournalEntry>, JournalError> {
        if records.is_empty() {
            return Err(JournalError::EmptyBatch);
        }
        let _guard = self.append_guard.lock().await;
        let path = self.path.clone();
        let lock_path = self.lock_path.clone();
        let clock = self.clock.clone();
        #[cfg(any(test, feature = "test-instrumentation"))]
        let stamp_reads = self.stamp_reads.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = FileLock::acquire_exclusive(&lock_path)?;
            let (entries, valid_len, file_len) = parse_journal(&path)?;
            // Story 18.2 (AC2, P-2): ONE clock read, inside the flock, after
            // the tail (and therefore `seq`) is known. Clamp it to the last
            // durable nonlegacy timestamp so a wall-clock rollback cannot
            // produce descending persisted time.
            let recorded_at_ms = clamp_recorded_at_ms(&entries, clock.wall_now_ms());
            #[cfg(any(test, feature = "test-instrumentation"))]
            stamp_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            append_records_locked(
                &path,
                &entries,
                valid_len,
                file_len,
                records,
                recorded_at_ms,
            )
        })
        .await
        .expect("journal append task panicked")
    }

    /// Story 18.2 structural ratchet (Rule 4): how many times this journal has
    /// read its clock. The invariant "`seq` order never contradicts
    /// `recorded_at_ms` order" cannot be raced into failure — `flock`
    /// serializes correct code — so it is proven by counting instead: exactly
    /// one stamp per append batch, taken inside the lock. A mutant that stamps
    /// per record, or that stamps at the emitter, changes this count.
    ///
    /// Per-instance, never a process-global static: a ratchet an unrelated
    /// test can trip is not a ratchet.
    #[cfg(any(test, feature = "test-instrumentation"))]
    #[must_use]
    pub fn stamp_reads(&self) -> u64 {
        self.stamp_reads.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Append a group of records as ONE atomic journal line (`JournalRecord::
    /// Batch`). Unlike `append_batch` (N lines), a crash mid-write leaves an
    /// incomplete final line that the torn-tail repair discards WHOLE — so a
    /// cascade's terminal checkpoints are all-or-nothing on recovery (R7). The
    /// records are transparently flattened back on `load`.
    pub async fn append_atomic_batch(
        &self,
        records: Vec<JournalRecord>,
    ) -> Result<JournalEntry, JournalError> {
        if records.is_empty() {
            return Err(JournalError::EmptyBatch);
        }
        self.append(JournalRecord::Batch(records)).await
    }

    /// Load the canonical prefix. A torn or malformed trailing line is ignored;
    /// corruption anywhere before the tail fails closed.
    pub async fn load(&self) -> Result<Vec<JournalEntry>, JournalError> {
        #[cfg(any(test, feature = "test-instrumentation"))]
        NODE_JOURNAL_LOAD_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _guard = self.append_guard.lock().await;
        let path = self.path.clone();
        let lock_path = self.lock_path.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = FileLock::acquire_shared(&lock_path)?;
            let (entries, _, _) = parse_journal(&path)?;
            Ok(flatten_batches(entries))
        })
        .await
        .expect("journal load task panicked")
    }

    /// Return a prune proof only when the latest durable checkpoint for this
    /// node is terminal.
    pub async fn journaled_terminal(
        &self,
        node: &AgentId,
    ) -> Result<Option<JournaledTerminalCheckpoint>, JournalError> {
        let latest = self
            .load()
            .await?
            .into_iter()
            .filter_map(|entry| match entry.record {
                JournalRecord::Checkpoint(checkpoint) if checkpoint.id == *node => {
                    Some((entry.seq, checkpoint))
                }
                _ => None,
            })
            .next_back();
        Ok(latest.and_then(|(seq, checkpoint)| {
            checkpoint
                .state
                .is_terminal()
                .then(|| JournaledTerminalCheckpoint::new(checkpoint, seq))
        }))
    }

    /// Replay journaled room events through the production domain fold.
    /// Foreign-host registrations receive a derived unavailable marker; no
    /// live handle is fabricated and the journal remains the only store.
    pub async fn project_room(
        &self,
        current_host_id: &str,
    ) -> Result<OrchestrationRoom, JournalError> {
        let entries = self.load().await?;
        let events = entries.into_iter().filter_map(|entry| match entry.record {
            JournalRecord::Room(event) => Some(event),
            _ => None,
        });
        Ok(OrchestrationRoom::project_for_host(
            self.room_id.clone(),
            events,
            current_host_id,
        ))
    }
}

/// Read-only workspace journal opener for observer surfaces.
///
/// Unlike [`NodeJournal::open_workspace`], constructing this reader performs
/// no filesystem writes: it does not create `.rustain/`, the room journal, or
/// its advisory lock file. A missing journal is the honest empty history for a
/// workspace that has never orchestrated a subagent.
#[derive(Clone, Debug)]
pub struct WorkspaceJournalReader {
    path: PathBuf,
    lock_path: PathBuf,
}

impl WorkspaceJournalReader {
    /// Address the workspace's deterministic room journal without opening it.
    #[must_use]
    pub fn open_workspace(workspace: &Path) -> Self {
        let room_id = OrchestrationRoomId::parse(format!(
            "room-{}",
            crate::infrastructure::paths::workspace_hash(workspace)
        ))
        .expect("workspace hash produces a valid room id");
        Self::open(workspace, room_id)
    }

    /// Address one room journal without creating or modifying it.
    #[must_use]
    pub fn open(workspace: &Path, room_id: OrchestrationRoomId) -> Self {
        let directory = workspace.join(".rustain").join("rooms");
        Self {
            path: directory.join(format!("{}.jsonl", room_id.as_str())),
            lock_path: directory.join(format!("{}.lock", room_id.as_str())),
        }
    }

    fn load_entries_blocking(&self) -> Result<Vec<JournalEntry>, JournalError> {
        // Do not even open the lock path when the journal does not exist: a
        // first `team log` must leave an empty workspace byte-for-byte alone.
        match std::fs::File::open(&self.path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        }

        // Current writers create and lock this sidecar before appending. Legacy
        // journals may predate it; read those without manufacturing a lock
        // file. When it exists, open it read-only so a shared flock still
        // brackets the durable point-in-time read without truncating it.
        let _lock = FileLock::acquire_existing_shared(&self.lock_path)?;
        let (entries, _, _) = parse_journal(&self.path)?;
        Ok(flatten_batches(entries))
    }

    /// Story 19.16g — the cheap head probe **with** the identity of the file
    /// it read. Never creates the journal or its lock; a missing journal is
    /// the empty history (`head == 0`, no stamp).
    ///
    /// The head is the tail reader's last valid line, so a malformed suffix
    /// makes this probe not worst-case O(1), and an interior defect is
    /// invisible to it — which is why callers compare the stamp as well.
    ///
    /// # Errors
    ///
    /// I/O failure, or an unlocked legacy journal that changed mid-read.
    pub fn probe_blocking(&self) -> Result<JournalProbe, JournalError> {
        let Some(mut observed) = self.open_observed()? else {
            return Ok(JournalProbe::default());
        };
        let len = observed.before.len;
        let head = latest_valid_seq_in(&mut observed.file, len)?;
        let stamp = observed.finish()?;
        Ok(JournalProbe {
            head,
            stamp: Some(stamp),
        })
    }

    /// Story 19.16g — one full structural read, returning the entries with
    /// the head and file stamp **of this read**: never a separately probed
    /// later head, so an older snapshot is never labelled with a newer file
    /// state.
    ///
    /// # Errors
    ///
    /// Everything [`RoomJournalReader::load_entries`] refuses (corrupt
    /// interior line, unsupported schema, sequence gap), plus an unlocked
    /// legacy journal that changed mid-read.
    ///
    /// [`RoomJournalReader::load_entries`]: crate::domain::ports::RoomJournalReader::load_entries
    pub fn snapshot_blocking(&self) -> Result<JournalSnapshot, JournalError> {
        let Some(mut observed) = self.open_observed()? else {
            return Ok(JournalSnapshot::default());
        };
        let mut bytes = Vec::new();
        observed.file.read_to_end(&mut bytes)?;
        let stamp = observed.finish()?;
        let (entries, _, _) = parse_entries(&bytes)?;
        let head = entries.last().map_or(0, |entry| entry.seq);
        Ok(JournalSnapshot {
            entries: flatten_batches(entries),
            head,
            stamp: Some(stamp),
        })
    }

    /// Open the journal and bracket the read: the writers' existing shared
    /// lock when its sidecar exists; otherwise (a legacy journal) a
    /// before/after metadata comparison in [`ObservedJournal::finish`].
    fn open_observed(&self) -> Result<Option<ObservedJournal>, JournalError> {
        let file = match std::fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let lock = FileLock::acquire_existing_shared(&self.lock_path)?;
        let before = JournalFileStamp::of(&file.metadata()?);
        Ok(Some(ObservedJournal { file, lock, before }))
    }
}

/// Story 19.16g — identity and metadata of the journal file one read
/// observed. Detects ordinary same-head rewrites (a changed row, an interior
/// corruption, a replaced file); it is **not** an integrity claim — a
/// same-size rewrite within the filesystem's timestamp granularity, or a
/// malicious same-size, same-timestamp one, is outside the unsigned
/// journal's guarantees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalFileStamp {
    device: u64,
    inode: u64,
    len: u64,
    modified_ns: i128,
    changed_ns: i128,
}

impl JournalFileStamp {
    fn of(metadata: &std::fs::Metadata) -> Self {
        let nanos = |time: std::io::Result<std::time::SystemTime>| {
            time.ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(-1, |elapsed| elapsed.as_nanos() as i128)
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                device: metadata.dev(),
                inode: metadata.ino(),
                len: metadata.len(),
                modified_ns: nanos(metadata.modified()),
                changed_ns: i128::from(metadata.ctime()) * 1_000_000_000
                    + i128::from(metadata.ctime_nsec()),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                device: 0,
                inode: 0,
                len: metadata.len(),
                modified_ns: nanos(metadata.modified()),
                changed_ns: 0,
            }
        }
    }
}

/// The head a cheap tail probe saw, with the file it came from. `stamp` is
/// `None` only for a missing journal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JournalProbe {
    pub head: u64,
    pub stamp: Option<JournalFileStamp>,
}

/// One completed full read: its entries plus the head and stamp **of that
/// read**.
#[derive(Clone, Debug, Default)]
pub struct JournalSnapshot {
    pub entries: Vec<JournalEntry>,
    pub head: u64,
    pub stamp: Option<JournalFileStamp>,
}

struct ObservedJournal {
    file: std::fs::File,
    lock: Option<FileLock>,
    before: JournalFileStamp,
}

impl ObservedJournal {
    /// Close the read bracket. Under the writers' shared lock the file cannot
    /// change; an unlocked legacy read is accepted only when the metadata
    /// before and after agree.
    fn finish(self) -> Result<JournalFileStamp, JournalError> {
        if self.lock.is_none() {
            let after = JournalFileStamp::of(&self.file.metadata()?);
            if after != self.before {
                return Err(JournalError::Io(std::io::Error::other(
                    "the journal changed during an unlocked read; retry",
                )));
            }
        }
        Ok(self.before)
    }
}

fn latest_valid_seq(path: &Path) -> Result<u64, JournalError> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    latest_valid_seq_in(&mut file, len)
}

fn latest_valid_seq_in(file: &mut std::fs::File, len: u64) -> Result<u64, JournalError> {
    const CHUNK_BYTES: u64 = 8 * 1024;

    let mut position = len;
    let mut suffix = Vec::new();

    while position > 0 {
        let chunk_len = position.min(CHUNK_BYTES);
        position -= chunk_len;
        file.seek(std::io::SeekFrom::Start(position))?;
        let mut combined = vec![0u8; chunk_len as usize];
        file.read_exact(&mut combined)?;
        combined.extend_from_slice(&suffix);

        let mut end = combined.len();
        while let Some(newline) = combined[..end].iter().rposition(|byte| *byte == b'\n') {
            if let Some(seq) = parse_tail_seq(&combined[newline + 1..end]) {
                return Ok(seq);
            }
            end = newline;
        }
        suffix = combined[..end].to_vec();
    }

    Ok(parse_tail_seq(&suffix).unwrap_or(0))
}

fn parse_tail_seq(line: &[u8]) -> Option<u64> {
    let start = line.iter().position(|byte| !byte.is_ascii_whitespace())?;
    let end = line.iter().rposition(|byte| !byte.is_ascii_whitespace())? + 1;
    serde_json::from_slice::<JournalEntry>(&line[start..end])
        .ok()
        .map(|entry| entry.seq)
}

#[async_trait::async_trait]
impl crate::domain::ports::RoomJournalReader for WorkspaceJournalReader {
    async fn load_entries(
        &self,
    ) -> Result<Vec<JournalEntry>, crate::domain::ports::RoomJournalError> {
        let reader = self.clone();
        tokio::task::spawn_blocking(move || reader.load_entries_blocking())
            .await
            .expect("read-only journal load task panicked")
            .map_err(|error| crate::domain::ports::RoomJournalError::Read(error.to_string()))
    }

    async fn latest_seq(&self) -> Result<u64, crate::domain::ports::RoomJournalError> {
        let reader = self.clone();
        tokio::task::spawn_blocking(move || {
            match std::fs::File::open(&reader.path) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
                Err(error) => return Err(JournalError::Io(error)),
            }
            let _lock = FileLock::acquire_existing_shared(&reader.lock_path)?;
            latest_valid_seq(&reader.path)
        })
        .await
        .expect("read-only journal head task panicked")
        .map_err(|error| crate::domain::ports::RoomJournalError::Read(error.to_string()))
    }
}

/// Read side of the room journal (Story 18.2, AC3).
///
/// Exists so `adapters/tui` and `adapters/cli` can fold the durable stream
/// without holding a concrete `NodeJournal` — the same inversion
/// `NodeRoomJournal` performs for the write side.
///
/// `load()` is O(whole file) on every call: there is no tail read and no
/// index. A refreshing viewer must not poll it in a hot loop.
#[async_trait::async_trait]
impl crate::domain::ports::RoomJournalReader for NodeJournal {
    async fn load_entries(
        &self,
    ) -> Result<Vec<JournalEntry>, crate::domain::ports::RoomJournalError> {
        self.load()
            .await
            .map_err(|error| crate::domain::ports::RoomJournalError::Read(error.to_string()))
    }

    async fn latest_seq(&self) -> Result<u64, crate::domain::ports::RoomJournalError> {
        let path = self.path.clone();
        let lock_path = self.lock_path.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = FileLock::acquire_existing_shared(&lock_path)?;
            latest_valid_seq(&path)
        })
        .await
        .expect("journal head task panicked")
        .map_err(|error| crate::domain::ports::RoomJournalError::Read(error.to_string()))
    }
}

/// Story 17.2c (D4): the ledger's durable conservation-head recorder. Each
/// snapshot is written as its OWN single-record atomic batch (fsynced under the
/// cross-process flock, torn-tail-safe like every other record), so a caller's
/// write-ahead flush is all-or-nothing. Reuses the D2 batch primitive — no
/// second log.
#[async_trait::async_trait]
impl crate::domain::ports::LedgerJournalSink for NodeJournal {
    async fn journal_conservation(
        &self,
        record: crate::domain::models::LedgerConservationRecord,
    ) -> Result<(), crate::domain::ports::LedgerJournalError> {
        self.append_atomic_batch(vec![JournalRecord::LedgerConservation(record)])
            .await
            .map(|_| ())
            .map_err(|error| crate::domain::ports::LedgerJournalError(error.to_string()))
    }
}

/// Repair a torn trailing record (only the last line can be partial in an
/// append log), then append `records` with a freshly re-derived sequence.
/// The caller MUST hold the exclusive file lock.
fn append_records_locked(
    path: &Path,
    entries: &[JournalEntry],
    valid_len: usize,
    file_len: usize,
    records: Vec<JournalRecord>,
    recorded_at_ms: i64,
) -> Result<Vec<JournalEntry>, JournalError> {
    // Test seam: a `<journal>.stall` sidecar models a slow disk (see the bounded append).
    #[cfg(test)]
    while path.with_extension("stall").exists() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let mut seq = entries.last().map_or(Ok(1u64), |entry| {
        entry
            .seq
            .checked_add(1)
            .ok_or(JournalError::SequenceExhausted)
    })?;
    let mut out = Vec::with_capacity(records.len());
    let mut encoded = Vec::new();
    for record in records {
        let entry = JournalEntry::new(seq, record, recorded_at_ms);
        encoded.extend_from_slice(&serde_json::to_vec(&entry)?);
        encoded.push(b'\n');
        out.push(entry);
        seq = seq.checked_add(1).ok_or(JournalError::SequenceExhausted)?;
    }

    if valid_len != file_len {
        let file = std::fs::OpenOptions::new().write(true).open(path)?;
        file.set_len(valid_len as u64)?;
        file.sync_all()?;
    }

    let mut file = open_or_create_append(path)?;
    file.write_all(&encoded)?;
    file.sync_all()?;
    Ok(out)
}

/// Clamp a new wall-clock reading to the last durable nonlegacy timestamp.
///
/// The caller holds the cross-process append lock, so the tail inspected here
/// is the tail this append will follow. `0` is the legacy "timestamp absent"
/// sentinel and deliberately does not constrain a current clock reading.
fn clamp_recorded_at_ms(entries: &[JournalEntry], wall_now_ms: i64) -> i64 {
    entries
        .iter()
        .rev()
        .find(|entry| entry.has_timestamp())
        .map_or(wall_now_ms, |entry| wall_now_ms.max(entry.recorded_at_ms))
}

/// An OS advisory file lock (unix `flock`). Released on drop.
struct FileLock {
    #[allow(dead_code)]
    file: std::fs::File,
}

#[cfg(feature = "session-visit")]
tokio::task_local! {
    /// Set by callers that append while holding a tree-wide guard: the append must not wait.
    pub(super) static NONBLOCKING_APPEND: bool;
}

impl FileLock {
    fn acquire_exclusive(path: &Path) -> Result<Self, JournalError> {
        Self::acquire(path, true, false)
    }

    /// Exclusive, but never waits: a lock held elsewhere is `WouldBlock`.
    fn try_acquire_exclusive(path: &Path) -> Result<Self, JournalError> {
        Self::acquire(path, true, true)
    }

    fn acquire_shared(path: &Path) -> Result<Self, JournalError> {
        Self::acquire(path, false, false)
    }

    /// Acquire a shared lock only if a writer has already created its sidecar.
    ///
    /// Observer paths must not create or truncate a lock merely to inspect a
    /// journal. A missing sidecar is valid for a readable legacy journal.
    fn acquire_existing_shared(path: &Path) -> Result<Option<Self>, JournalError> {
        let mut options = Self::lock_options();
        let file = match options.read(true).open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        Self::verify_file(path, &file)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: fd is valid and owned by `file` for the duration.
            let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) };
            if ret != 0 {
                return Err(JournalError::Io(std::io::Error::last_os_error()));
            }
        }
        Ok(Some(Self { file }))
    }

    fn acquire(path: &Path, exclusive: bool, non_blocking: bool) -> Result<Self, JournalError> {
        let file = Self::lock_options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        Self::verify_file(path, &file)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let mut op = if exclusive {
                libc::LOCK_EX
            } else {
                libc::LOCK_SH
            };
            if non_blocking {
                op |= libc::LOCK_NB;
            }
            // SAFETY: fd is valid and owned by `file` for the duration.
            let ret = unsafe { libc::flock(file.as_raw_fd(), op) };
            if ret != 0 {
                return Err(JournalError::Io(std::io::Error::last_os_error()));
            }
        }
        Ok(Self { file })
    }

    fn lock_options() -> std::fs::OpenOptions {
        let mut options = std::fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        options
    }

    fn verify_file(path: &Path, file: &std::fs::File) -> Result<(), JournalError> {
        let descriptor = file.metadata()?;
        let named = std::fs::symlink_metadata(path)?;
        if !descriptor.is_file()
            || !named.is_file()
            || JournalFileStamp::of(&descriptor) != JournalFileStamp::of(&named)
        {
            return Err(std::io::Error::other("not the canonical room lock file").into());
        }
        Ok(())
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: fd is valid until `file` drops after this.
            unsafe {
                libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

fn open_or_create_append(path: &Path) -> Result<std::fs::File, JournalError> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

fn sync_directory(directory: &Path) -> Result<(), JournalError> {
    #[cfg(unix)]
    {
        let handle = std::fs::File::open(directory)?;
        handle.sync_all()?;
    }
    Ok(())
}

/// Expand any atomic `JournalRecord::Batch` line into its individual records,
/// each inheriting the batch line's sequence number **and timestamp**.
/// Downstream folds (room projection, recovery, terminal-proof, obligations)
/// then see a flat stream and need no batch awareness; the atomicity was
/// already enforced at write time (one line = all-or-nothing under the
/// torn-tail repair).
pub(super) fn flatten_batches(entries: Vec<JournalEntry>) -> Vec<JournalEntry> {
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry.record {
            JournalRecord::Batch(records) => {
                for record in records {
                    out.push(JournalEntry {
                        schema_version: entry.schema_version,
                        seq: entry.seq,
                        recorded_at_ms: entry.recorded_at_ms,
                        record,
                    });
                }
            }
            _ => out.push(entry),
        }
    }
    out
}

fn parse_journal(path: &Path) -> Result<(Vec<JournalEntry>, usize, usize), JournalError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), 0, 0));
        }
        Err(error) => return Err(error.into()),
    };
    parse_entries(&bytes)
}

fn parse_entries(bytes: &[u8]) -> Result<(Vec<JournalEntry>, usize, usize), JournalError> {
    let file_len = bytes.len();
    let mut entries = Vec::new();
    let mut valid_len = 0usize;
    let mut expected_seq = 1u64;
    let mut lines = bytes.split_inclusive(|byte| *byte == b'\n').peekable();

    while let Some(raw_line) = lines.next() {
        let Some(entry) = parse_entry(raw_line, expected_seq, lines.peek().is_none())? else {
            break;
        };
        expected_seq += 1;
        entries.push(entry);
        valid_len += raw_line.len();
    }

    Ok((entries, valid_len, file_len))
}

fn parse_entry(
    raw_line: &[u8],
    expected_seq: u64,
    is_last: bool,
) -> Result<Option<JournalEntry>, JournalError> {
    if is_last && !raw_line.ends_with(b"\n") {
        return Ok(None);
    }
    let line = raw_line.strip_suffix(b"\n").unwrap_or(raw_line);
    let entry = match serde_json::from_slice::<JournalEntry>(line) {
        Ok(entry) => entry,
        Err(_) if is_last => return Ok(None),
        Err(source) => {
            return Err(JournalError::CorruptRecord {
                line: expected_seq as usize,
                source,
            });
        }
    };
    if entry.schema_version != NODE_JOURNAL_SCHEMA_VERSION {
        return Err(JournalError::UnsupportedSchema {
            found: entry.schema_version,
            supported: NODE_JOURNAL_SCHEMA_VERSION,
        });
    }
    if entry.seq != expected_seq {
        return Err(JournalError::InvalidSequence {
            expected: expected_seq,
            found: entry.seq,
        });
    }
    if expected_seq == u64::MAX {
        return Err(JournalError::SequenceExhausted);
    }
    Ok(Some(entry))
}

#[non_exhaustive]
#[derive(Debug, Error)]
pub enum JournalError {
    #[error("journal I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("journal serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("journal record {line} is corrupt: {source}")]
    CorruptRecord {
        line: usize,
        #[source]
        source: serde_json::Error,
    },
    #[error("unsupported journal schema {found}; supported schema is {supported}")]
    UnsupportedSchema { found: u32, supported: u32 },
    #[error("journal sequence is not contiguous: expected {expected}, found {found}")]
    InvalidSequence { expected: u64, found: u64 },
    #[error("journal append batch must contain at least one record")]
    EmptyBatch,
    #[error("journal sequence space exhausted")]
    SequenceExhausted,
}

#[cfg(test)]
mod park_claim_tests {
    use super::*;

    fn parked_spec(id: AgentId) -> crate::domain::models::orchestration::SpokeSpec {
        crate::domain::models::orchestration::SpokeSpec {
            id,
            label: "parked".into(),
            prompt: "resume".into(),
            effective_model: "test".into(),
            tier: crate::domain::models::ModelTier::Flagship,
            tools_allow: crate::domain::models::ToolPolicy::InheritFromParent,
            waits_for: vec![AgentId::new()],
            role: crate::domain::models::orchestration::SpokeRole::Leaf,
            agent_definition: None,
        }
    }

    #[tokio::test]
    async fn park_claim_is_cross_instance_owner_qualified_and_expiring() {
        let workspace = tempfile::tempdir().unwrap();
        let journal_a = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        let journal_b = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        let node = AgentId::new();
        journal_a
            .append(JournalRecord::Parked {
                node: node.clone(),
                producers: Vec::new(),
                spec: parked_spec(AgentId::new()),
                concurrency: 1,
            })
            .await
            .unwrap();

        let claim_a = AgentId::new();
        let claim_b = AgentId::new();
        let claim_c = AgentId::new();
        assert!(
            journal_a
                .claim_parks(std::slice::from_ref(&node), claim_a.clone(), 0, 100)
                .await
                .unwrap()
        );
        assert!(
            !journal_b
                .claim_parks(std::slice::from_ref(&node), claim_b.clone(), 50, 100)
                .await
                .unwrap(),
            "a live claim excludes another process"
        );
        assert!(
            journal_b
                .claim_parks(std::slice::from_ref(&node), claim_b.clone(), 101, 100)
                .await
                .unwrap(),
            "an expired owner can be replaced"
        );
        journal_a
            .release_park_claims(std::slice::from_ref(&node), &claim_a)
            .await
            .unwrap();
        assert!(
            !journal_a
                .claim_parks(std::slice::from_ref(&node), claim_c.clone(), 102, 100)
                .await
                .unwrap(),
            "a stale release cannot erase the newer owner"
        );
        journal_b
            .release_park_claims(std::slice::from_ref(&node), &claim_b)
            .await
            .unwrap();
        assert!(
            journal_a
                .claim_parks(std::slice::from_ref(&node), claim_c, 102, 100)
                .await
                .unwrap()
        );
    }
}

#[cfg(test)]
mod workspace_reader_tests {
    use super::*;
    use crate::domain::ports::RoomJournalReader as _;

    fn write_one_entry(reader: &WorkspaceJournalReader) -> Vec<u8> {
        std::fs::create_dir_all(reader.path.parent().unwrap()).unwrap();
        let entry = JournalEntry::new(
            1,
            JournalRecord::AliasBound {
                node: AgentId::new(),
                alias: "read-only-fixture".to_owned(),
            },
            1_700_000_000_000,
        );
        let mut bytes = serde_json::to_vec(&entry).unwrap();
        bytes.push(b'\n');
        std::fs::write(&reader.path, &bytes).unwrap();
        bytes
    }

    #[tokio::test]
    async fn read_only_workspace_reader_leaves_a_missing_workspace_unmodified() {
        let workspace = tempfile::tempdir().unwrap();
        let reader = WorkspaceJournalReader::open_workspace(workspace.path());

        assert!(reader.load_entries().await.unwrap().is_empty());
        assert!(
            !workspace.path().join(".rustain").exists(),
            "a read-only observer must not create a workspace, journal, or lock"
        );
        assert_eq!(reader.latest_seq().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn read_only_workspace_reader_reads_without_creating_or_truncating_locks() {
        let workspace = tempfile::tempdir().unwrap();
        let reader = WorkspaceJournalReader::open_workspace(workspace.path());
        let journal_bytes = write_one_entry(&reader);

        let entries = reader.load_entries().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(std::fs::read(&reader.path).unwrap(), journal_bytes);
        assert!(
            !reader.lock_path.exists(),
            "a readable legacy journal must not need a lock file"
        );

        std::fs::write(&reader.lock_path, b"do-not-truncate").unwrap();
        assert_eq!(reader.load_entries().await.unwrap().len(), 1);
        assert_eq!(
            std::fs::read(&reader.lock_path).unwrap(),
            b"do-not-truncate",
            "shared observer locking must not truncate an existing writer lock"
        );

        assert_eq!(reader.latest_seq().await.unwrap(), 1);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&reader.path)
            .unwrap()
            .write_all(b"{\"torn\":")
            .unwrap();
        assert_eq!(
            reader.latest_seq().await.unwrap(),
            1,
            "a malformed crash tail must not hide the last valid sequence"
        );
    }
}

/// Concrete [`crate::domain::ports::RoomJournal`] over a `NodeJournal` +
/// the domain-event bus (Story 17.5a, ADR-17-5-01 D2). Durable-first,
/// bus-second: the journal append must succeed before the bus emit is
/// attempted, matching `orchestrator::persist_room_event`.
pub struct NodeRoomJournal {
    journal: std::sync::Arc<NodeJournal>,
    event_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::domain::events::AppEvent>>,
}

impl NodeRoomJournal {
    pub fn new(
        journal: std::sync::Arc<NodeJournal>,
        event_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::domain::events::AppEvent>>,
    ) -> Self {
        Self { journal, event_tx }
    }
}

#[async_trait::async_trait]
impl crate::domain::ports::RoomJournal for NodeRoomJournal {
    async fn record_event(
        &self,
        event: RoomEvent,
    ) -> Result<(), crate::domain::ports::RoomJournalError> {
        use crate::domain::ports::RoomJournalError;
        self.journal
            .append_room(event.clone())
            .await
            .map_err(|error| RoomJournalError::Append(error.to_string()))?;
        if let Some(tx) = &self.event_tx {
            let _ = tx.send(crate::domain::events::AppEvent::DomainEvent(event.into()));
        }
        Ok(())
    }
}

/// 17.5b — `ArtifactSink` impl backed by the real `ArtifactStore` +
/// `NodeJournal`. The composition root supplies the coordinator `authority`,
/// the `host` and — since 18.3a-b — the `operator` address: orchestrator-only
/// fields the MCP adapter structurally cannot reach (story Task 6 / C4).
/// Writes `ArtifactCreated` then `TicketAssigned`, durable-first / bus-second,
/// mirroring `persist_room_event`.
///
/// ⛔ **The `ArtifactSink` trait signature does not change.** The addressee is
/// a third field of exactly the kind `authority` and `host` already are, so no
/// port widens (ADR-11-3 rule 3) and no dead method appears (R-9).
pub struct JournalArtifactSink {
    store: std::sync::Arc<dyn crate::domain::ports::ArtifactStore>,
    room: std::sync::Arc<dyn crate::domain::ports::RoomJournal>,
    authority: crate::domain::models::CapabilityTokenId,
    host: crate::domain::models::HostBinding,
    /// Durable address of the human this sink files blocking work to
    /// (18.3a-b, AC1). A constructor parameter, never a setter
    /// (`ADR-18-3-01` D4): the composition root owns the slot.
    operator: crate::domain::models::AgentId,
}

impl JournalArtifactSink {
    pub fn new(
        store: std::sync::Arc<dyn crate::domain::ports::ArtifactStore>,
        room: std::sync::Arc<dyn crate::domain::ports::RoomJournal>,
        authority: crate::domain::models::CapabilityTokenId,
        host: crate::domain::models::HostBinding,
        operator: crate::domain::models::AgentId,
    ) -> Self {
        Self {
            store,
            room,
            authority,
            host,
            operator,
        }
    }
}

#[async_trait::async_trait]
impl crate::domain::ports::ArtifactSink for JournalArtifactSink {
    async fn write_input_request(
        &self,
        producer: &crate::domain::models::AgentId,
        node: &crate::domain::models::AgentId,
        body: serde_json::Value,
    ) -> Result<crate::domain::models::ArtifactId, crate::domain::ports::ArtifactSinkError> {
        use crate::domain::models::{
            ArtifactKind, EvidenceArtifactDraft, RoomEvent, TicketAddressee,
        };
        use crate::domain::ports::{ArtifactSinkError, RoomJournal};
        let bytes = serde_json::to_vec(&body)
            .map_err(|e| ArtifactSinkError::Write(format!("serialize body: {e}")))?;
        let artifact = self
            .store
            .put(
                EvidenceArtifactDraft {
                    kind: ArtifactKind::InputRequest,
                    producer: producer.clone(),
                    authority: self.authority,
                    provenance: Vec::new(),
                    depends_on: Vec::new(),
                    review: None,
                    host: self.host.clone(),
                },
                &bytes,
            )
            .await
            .map_err(|e| ArtifactSinkError::Write(e.to_string()))?;
        let id = artifact.id.clone();
        self.room
            .record_event(RoomEvent::ArtifactCreated { artifact })
            .await
            .map_err(|e| ArtifactSinkError::Write(e.to_string()))?;
        self.room
            .record_event(RoomEvent::TicketAssigned {
                node: node.clone(),
                artifact: id.clone(),
                // FR152: the ticket records **who must act**, and the variant
                // carries the authority consequence — addressing a human is a
                // durable attribution and grants nothing.
                to: Some(TicketAddressee::Operator {
                    id: self.operator.clone(),
                }),
            })
            .await
            .map_err(|e| ArtifactSinkError::Write(e.to_string()))?;
        Ok(id)
    }
}

#[non_exhaustive]
#[derive(Debug, Error)]
pub enum RecoveryError {
    #[error(transparent)]
    Journal(#[from] JournalError),
    #[error("node recovery requires the daemon-singleton lock")]
    SingletonLockRequired,
    #[error("daemon singleton is already held by a live process")]
    SingletonBusy,
    #[error("daemon singleton lock I/O failed: {0}")]
    LockIo(std::io::Error),
    #[error("node restore failed: {0}")]
    Restore(String),
}

#[cfg(test)]
mod engagement_recognition_tests {
    use super::*;
    use crate::domain::models::CorrelationId;
    use crate::domain::models::artifact::ContentHash;
    use crate::domain::models::orchestration_room::LocalEngageReceipt;

    /// A journal holding `local_engagement` rows written by a `local-engage` build loads in
    /// every build (this test is not feature-gated), and the room projection hides them.
    #[tokio::test]
    async fn feature_written_engagement_rows_load_in_every_build_and_stay_hidden() {
        let workspace = tempfile::tempdir().unwrap();
        let journal = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        let attempt = AgentId::new();
        let digest = ContentHash::from_bytes([0x11; 32]);
        for receipt in [
            LocalEngageReceipt::Recorded,
            LocalEngageReceipt::Attached {
                request: "private-request".into(),
            },
            LocalEngageReceipt::Unknown,
        ] {
            journal
                .append_room(RoomEvent::LocalEngagement {
                    root: "root".into(),
                    attempt: attempt.clone(),
                    correlation: CorrelationId::new("private-correlation"),
                    digest,
                    receipt,
                })
                .await
                .unwrap();
        }
        let raw = std::fs::read_to_string(journal.path()).unwrap();
        assert_eq!(raw.matches("\"event\":\"local_engagement\"").count(), 3);
        let events: Vec<RoomEvent> = journal
            .load()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry.record {
                JournalRecord::Room(event) => Some(event),
                _ => None,
            })
            .collect();
        assert_eq!(events.len(), 3);
        let id = OrchestrationRoomId::new();
        assert_eq!(
            OrchestrationRoom::project(id.clone(), events),
            OrchestrationRoom::project(id, [])
        );
    }
}

#[cfg(all(test, feature = "session-visit"))]
mod visit_append_tests {
    use super::*;
    use crate::domain::models::artifact::{ArtifactKind, ContentHash, EvidenceArtifact};
    use crate::domain::models::capability_token::CapabilityTokenId;
    use crate::domain::models::orchestration_room::HostBinding;

    fn turn(attempt: AgentId, ordinal: u32) -> RoomEvent {
        let hash = ContentHash::default();
        RoomEvent::VisitTurnRecorded {
            root: "root".into(),
            attempt: attempt.clone(),
            ordinal,
            artifact: EvidenceArtifact {
                id: hash.into(),
                kind: ArtifactKind::Evidence,
                producer: attempt,
                content_hash: hash,
                authority: CapabilityTokenId::nil(),
                provenance: Vec::new(),
                depends_on: Vec::new(),
                review: None,
                host: HostBinding::new("host", "workspace"),
            },
            partial: false,
        }
    }

    #[tokio::test]
    async fn bounded_append_rejects_encoded_overflow_without_repairing_tail() {
        let workspace = tempfile::tempdir().unwrap();
        let journal = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        std::fs::write(journal.path(), b"torn").unwrap();
        assert!(
            journal
                .append_room_bounded(turn(AgentId::new(), 0), 4)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(journal.path()).unwrap(), b"torn");
    }

    #[tokio::test]
    async fn bounded_turn_append_serializes_instances_and_checks_batches() {
        let workspace = tempfile::tempdir().unwrap();
        let a = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        let b = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        let attempt = AgentId::new();
        let event = turn(attempt.clone(), 0);
        let (first, second) = tokio::join!(
            a.append_room_bounded(event.clone(), 65536),
            b.append_room_bounded(event, 65536),
        );
        assert_ne!(first.is_ok(), second.is_ok());
        let batched = turn(attempt, 1);
        a.append(JournalRecord::Batch(vec![JournalRecord::Batch(vec![
            JournalRecord::Room(batched.clone()),
        ])]))
        .await
        .unwrap();
        let before = std::fs::read(a.path()).unwrap();
        assert!(b.append_room_bounded(batched, 65536).await.is_err());
        assert_eq!(std::fs::read(a.path()).unwrap(), before);
    }

    #[tokio::test]
    async fn warm_projection_rejects_a_torn_external_append_until_ordinary_repair() {
        let workspace = tempfile::tempdir().unwrap();
        let journal = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        let attempt = AgentId::new();
        journal
            .append_room_bounded(turn(attempt.clone(), 1), 65536)
            .await
            .unwrap();
        let mut external = std::fs::OpenOptions::new()
            .append(true)
            .open(journal.path())
            .unwrap();
        external.write_all(b"{\"schema_version\":").unwrap();
        let file = || std::fs::File::open(journal.path()).unwrap();
        assert!(journal.visit_links(file(), "root".into()).await.is_err());
        assert!(
            journal
                .append_room_bounded(turn(attempt.clone(), 2), 65536)
                .await
                .is_err()
        );

        let other = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        assert_eq!(
            other
                .append_alias(attempt.clone(), "worker".into())
                .await
                .unwrap()
                .seq,
            2
        );
        assert!(journal.visit_links(file(), "root".into()).await.is_ok());
        assert_eq!(
            journal
                .append_room_bounded(turn(attempt, 2), 65536)
                .await
                .unwrap()
                .seq,
            3
        );
        assert_eq!(other.load().await.unwrap().len(), 3);
    }

    /// ENG-05: the conditional bounded append evaluates its check on the validated
    /// projection before writing, and a failed check writes nothing.
    #[cfg(feature = "local-engage")]
    #[tokio::test]
    async fn checked_append_writes_nothing_when_its_check_fails() {
        use crate::domain::models::CorrelationId;
        use crate::domain::models::orchestration_room::LocalEngageReceipt;

        let workspace = tempfile::tempdir().unwrap();
        let journal = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        let correlation = CorrelationId::new("checked");
        let attempt = AgentId::new();
        let event = RoomEvent::LocalEngagement {
            root: "root".into(),
            attempt: attempt.clone(),
            correlation: correlation.clone(),
            digest: ContentHash::default(),
            receipt: LocalEngageReceipt::Recorded,
        };
        let refused = journal
            .append_room_bounded_checked(
                event.clone(),
                Vec::new(),
                65536,
                correlation.clone(),
                attempt.clone(),
                |_rows, _turns| false,
            )
            .await;
        assert!(refused.is_err());
        assert_eq!(std::fs::metadata(journal.path()).unwrap().len(), 0);
        for expected_rows in [0, 1] {
            journal
                .append_room_bounded_checked(
                    event.clone(),
                    Vec::new(),
                    65536,
                    correlation.clone(),
                    attempt.clone(),
                    move |rows, _turns| rows.len() == expected_rows,
                )
                .await
                .unwrap();
        }
        assert_eq!(journal.load().await.unwrap().len(), 2);
    }

    /// ENG-04: an obligation row appended through the bounded, indexed path keeps the
    /// projection and the ordinary append in step, is not a Visit conflict, and is refused
    /// (writing nothing) when it would pass its byte budget.
    #[cfg(feature = "local-engage")]
    #[tokio::test]
    async fn bounded_obligation_rows_keep_the_projection_consistent_and_respect_the_budget() {
        let workspace = tempfile::tempdir().unwrap();
        let journal = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        let node = AgentId::new();
        let id = crate::domain::models::CorrelationId::new("obligation");
        for expected in [1, 2] {
            let row = journal
                .append_obligation_accepted_bounded(node.clone(), id.clone(), 65536)
                .await
                .unwrap();
            assert_eq!(row.seq, expected, "an obligation row never conflicts");
        }
        let len = std::fs::metadata(journal.path()).unwrap().len() as usize;
        let refused = journal
            .append_obligation_discharged_bounded(node.clone(), id.clone(), len)
            .await;
        assert!(refused.is_err());
        assert_eq!(
            std::fs::metadata(journal.path()).unwrap().len() as usize,
            len
        );

        let discharged = journal
            .append_obligation_discharged_bounded(node.clone(), id, 65536)
            .await
            .unwrap();
        assert_eq!(discharged.seq, 3);
        // The ordinary append and a bounded Visit row both continue the same sequence.
        let alias = journal
            .append_alias(node.clone(), "worker".into())
            .await
            .unwrap();
        assert_eq!(alias.seq, 4);
        let visit_row = journal
            .append_room_bounded(turn(node, 1), 65536)
            .await
            .unwrap();
        assert_eq!(visit_row.seq, 5);
        assert_eq!(journal.load().await.unwrap().len(), 5);
    }
}

/// E3 (visit-candidate-landing): the room-journal lock sidecar is opened no-follow, created
/// `0600`, never truncated and verified. Default-build tests: the hardening reaches every build.
#[cfg(all(test, unix))]
mod lock_sidecar_tests {
    use super::*;
    use crate::domain::ports::RoomJournalReader as _;
    use std::os::unix::fs::PermissionsExt;

    fn event() -> RoomEvent {
        RoomEvent::AdmissionDeferred {
            coordinator: AgentId::root(),
            spoke: "spoke".into(),
            gate: "gate".into(),
            principal: None,
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn journal_lines(journal: &NodeJournal) -> usize {
        std::fs::read_to_string(journal.path())
            .unwrap()
            .lines()
            .count()
    }

    #[tokio::test]
    async fn an_ordinary_append_refuses_a_symlinked_lock_and_leaves_its_target_unchanged() {
        let workspace = tempfile::tempdir().unwrap();
        let journal = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        journal.append_room(event()).await.unwrap();
        let target = workspace.path().join("outside-target");
        std::fs::write(&target, b"keep me").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&journal.lock_path).unwrap();
        std::os::unix::fs::symlink(&target, &journal.lock_path).unwrap();

        assert!(journal.append_room(event()).await.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep me");
        assert_eq!(mode(&target), 0o644);
        assert!(
            std::fs::symlink_metadata(&journal.lock_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(journal_lines(&journal), 1, "a refused lock appends nothing");
    }

    #[tokio::test]
    async fn a_freshly_created_lock_is_mode_0600() {
        let workspace = tempfile::tempdir().unwrap();
        let journal = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        assert!(!journal.lock_path.exists(), "control: open creates no lock");
        journal.append_room(event()).await.unwrap();
        assert_eq!(mode(&journal.lock_path), 0o600);
    }

    #[tokio::test]
    async fn a_lock_written_by_an_older_build_is_accepted_and_never_truncated() {
        let workspace = tempfile::tempdir().unwrap();
        let journal = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        std::fs::write(&journal.lock_path, b"older build").unwrap();
        std::fs::set_permissions(&journal.lock_path, std::fs::Permissions::from_mode(0o644))
            .unwrap();

        journal.append_room(event()).await.unwrap();
        journal.append_room(event()).await.unwrap();
        assert_eq!(journal.load().await.unwrap().len(), 2);
        assert_eq!(std::fs::read(&journal.lock_path).unwrap(), b"older build");
        assert_eq!(mode(&journal.lock_path), 0o644);
    }

    /// `O_NOFOLLOW` alone does not stop a non-regular lock path: an observer's read-only,
    /// non-blocking open of a FIFO succeeds, so only `verify_file` refuses it.
    #[tokio::test]
    async fn an_observer_refuses_a_non_regular_lock_sidecar() {
        use std::os::unix::ffi::OsStrExt;
        let workspace = tempfile::tempdir().unwrap();
        let journal = NodeJournal::open_workspace(workspace.path()).await.unwrap();
        journal.append_room(event()).await.unwrap();
        let reader = WorkspaceJournalReader::open_workspace(workspace.path());
        assert_eq!(
            reader.load_entries().await.unwrap().len(),
            1,
            "control: the observer reads the ordinary lock"
        );
        std::fs::remove_file(&journal.lock_path).unwrap();
        let fifo = std::ffi::CString::new(journal.lock_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

        assert!(reader.load_entries().await.is_err());
        assert_eq!(journal_lines(&journal), 1);
    }
}
