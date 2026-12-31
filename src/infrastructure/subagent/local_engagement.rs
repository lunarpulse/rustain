//! Host-local, metadata-only receipts for addressed instructions.
//! The bus remains the only transport; recovered reservations are never replayed.
//! Durable receipts are read through the bounded Visit journal projection (never
//! `NodeJournal::load`), and a reply is settled only against its exact committed turn.

use std::collections::HashMap;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::node_journal::{EngageRow, MAX_VISIT_JOURNAL_BYTES, TurnRow};
use super::session_history::{SessionHistory, TurnArtifact, VisitBacking, VisitError, hash_body};
use crate::domain::models::artifact::{ContentHash, EvidenceArtifact};
use crate::domain::models::node_journal::JournalRecord;
use crate::domain::models::orchestration_room::{LocalEngageReceipt, RoomEvent};
use crate::domain::models::{
    AgentDelivery, AgentId, AgentMessage, CorrelationId, Envelope, MessageHeader, MessageKind,
};
use crate::domain::ports::AgentMessageBus;

/// The registry facts one operator handoff needs: whether the addressed attempt is still a
/// running, owned, local node. A trait, so this ledger names no concrete registry; the
/// registry's own module implements it beside the type.
#[async_trait::async_trait]
pub trait EngageRegistry: Send + Sync {
    async fn engage_target_available(&self, attempt: &AgentId) -> bool;

    /// Runs `commit` (the reply's receipt row written together with the obligation's
    /// discharge) serialized with the registry's terminal accounting of `attempt`, and only
    /// while that accounting has not already settled the obligation: if it has, nothing is
    /// committed and the result is `Denied`. On success the registry forgets the
    /// obligation.
    async fn engage_settle_reply<'a>(
        &self,
        attempt: &AgentId,
        correlation: &CorrelationId,
        commit: futures::future::BoxFuture<'a, Result<(), VisitError>>,
    ) -> Result<(), VisitError>;
}

#[async_trait::async_trait]
impl<T: EngageRegistry + ?Sized> EngageRegistry for Arc<T> {
    async fn engage_target_available(&self, attempt: &AgentId) -> bool {
        (**self).engage_target_available(attempt).await
    }

    async fn engage_settle_reply<'a>(
        &self,
        attempt: &AgentId,
        correlation: &CorrelationId,
        commit: futures::future::BoxFuture<'a, Result<(), VisitError>>,
    ) -> Result<(), VisitError> {
        (**self)
            .engage_settle_reply(attempt, correlation, commit)
            .await
    }
}

pub use crate::domain::models::orchestration_room::LocalEngageRefusal;

/// Best-effort journal headroom below the Visit scan budget that one engagement keeps for
/// ITS OWN settle writes (`Attached`, the taint checkpoint, the reply turn row, `Replied`,
/// the obligation discharge): the `Recorded` receipt is admitted only while the journal
/// ends at least this far below the budget, and every later write of the engagement is
/// bounded by the budget itself. This is an allowance, not an exclusive reservation:
/// unrelated writers (every ordinary append, such as node lifecycle rows, is unbounded by
/// design because the budget is a scan limit and not a storage quota) can still consume it.
/// The failure mode is fail-safe: a refused bounded append leaves the receipt `Unknown`,
/// never a false `Replied`, and an obligation that cannot be discharged stays pending and
/// becomes a violation at recovery.
#[doc(hidden)]
pub const ENGAGE_SETTLE_HEADROOM: usize = 32 * 1024;
const MAX_INSTRUCTION: usize = 8 * 1024;
const MAX_RECEIPTS: usize = 65_536;
const MAX_CORRELATION: usize = 256;
const MAX_REQUEST: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LocalEngageTarget {
    pub root: String,
    pub attempt: AgentId,
}

#[derive(Clone, PartialEq, Eq)]
pub struct LocalEngageCommand {
    pub target: LocalEngageTarget,
    pub correlation: CorrelationId,
    pub text: String,
}

impl std::fmt::Debug for LocalEngageCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalEngageCommand")
            .field("target", &self.target)
            .field("correlation", &self.correlation)
            .field("text", &"[redacted]")
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalEngageStatus {
    Recorded,
    Accepted,
    Attached {
        request: String,
    },
    Replied {
        request: String,
        ordinal: u32,
        artifact: EvidenceArtifact,
    },
    Refused {
        reason: LocalEngageRefusal,
    },
    Unknown,
    /// Attached hosts only (Story 26.5, protocol 30): the daemon put the instruction into the
    /// agent's mailbox. An attached host keeps no journal to read a receipt or a reply back
    /// from, so this is the last word of the send; it does not say the agent read it.
    Handed,
}

#[derive(Clone, PartialEq, Eq)]
pub struct LocalEngageReply {
    pub text: String,
    pub backing: VisitBacking,
    pub expires_at_ms: Option<i64>,
}

impl std::fmt::Debug for LocalEngageReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalEngageReply")
            .field("text", &"[redacted]")
            .field("backing", &self.backing)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

#[derive(Clone)]
struct Reservation {
    target: LocalEngageTarget,
    digest: ContentHash,
    status: LocalEngageStatus,
}

/// The in-process receipt ledger. It lives inside `SessionHistory`'s tagged `State`, so it
/// adds no lock of its own and is only reachable through `SessionHistory::with_engagements`.
#[derive(Default)]
pub(super) struct Engagements {
    entries: HashMap<CorrelationId, Reservation>,
}

fn pending(status: &LocalEngageStatus) -> bool {
    matches!(
        status,
        LocalEngageStatus::Recorded
            | LocalEngageStatus::Accepted
            | LocalEngageStatus::Attached { .. }
    )
}

/// What a durable receipt means to a later process: an unfinished prefix is unknown.
fn restored(receipt: LocalEngageReceipt) -> LocalEngageStatus {
    match receipt {
        LocalEngageReceipt::Recorded
        | LocalEngageReceipt::Attached { .. }
        | LocalEngageReceipt::Unknown => LocalEngageStatus::Unknown,
        LocalEngageReceipt::Replied {
            request,
            ordinal,
            artifact,
        } => LocalEngageStatus::Replied {
            request,
            ordinal,
            artifact,
        },
        LocalEngageReceipt::Refused { reason } => LocalEngageStatus::Refused { reason },
    }
}

/// The folded durable prefix of one correlation: its reservation plus what the fold needs
/// to say about the sequence (the one `Attached` request, and whether a terminal row ended it).
struct Folded {
    reservation: Reservation,
    attached: Option<String>,
    terminal: bool,
}

/// Fold the journal-ordered rows of one correlation into its single reservation. Any
/// receipt that does not follow the one legal sequence (`Recorded`, at most one
/// `Attached`, then one terminal row) or that changes the target or digest is `Denied`.
fn fold_receipts(rows: Vec<EngageRow>) -> Result<Option<Reservation>, VisitError> {
    Ok(fold_detailed(rows)?.map(|folded| folded.reservation))
}

fn fold_detailed(rows: Vec<EngageRow>) -> Result<Option<Folded>, VisitError> {
    let mut found: Option<Reservation> = None;
    let mut attached: Option<String> = None;
    let mut terminal = false;
    for row in rows {
        let target = LocalEngageTarget {
            root: row.root,
            attempt: row.attempt,
        };
        if let Some(previous) = &found
            && (previous.target != target || previous.digest != row.digest)
        {
            return Err(VisitError::Denied);
        }
        if terminal {
            return Err(VisitError::Denied);
        }
        match &row.receipt {
            LocalEngageReceipt::Recorded if found.is_none() => {}
            LocalEngageReceipt::Attached { request }
                if found.is_some()
                    && attached.is_none()
                    && !request.is_empty()
                    && request.len() <= MAX_REQUEST =>
            {
                attached = Some(request.clone());
            }
            LocalEngageReceipt::Replied { request, .. } if attached.as_ref() == Some(request) => {
                terminal = true;
            }
            LocalEngageReceipt::Refused { .. } if found.is_some() && attached.is_none() => {
                terminal = true;
            }
            LocalEngageReceipt::Unknown if found.is_some() => terminal = true,
            _ => return Err(VisitError::Denied),
        }
        found = Some(Reservation {
            target,
            digest: row.digest,
            status: restored(row.receipt),
        });
    }
    Ok(found.map(|reservation| Folded {
        reservation,
        attached,
        terminal,
    }))
}

/// Whether the durable rows still end in exactly `Attached { request }` for this
/// reservation (no terminal row, same target and digest) and carry exactly one committed,
/// non-partial turn row for `ordinal` that cites `artifact`. Evaluated again at the append
/// boundary, where it is the predecessor check of the `Replied` row.
fn settles_reply(
    rows: &[EngageRow],
    turns: &[TurnRow],
    entry: &Reservation,
    request: &str,
    ordinal: u32,
    artifact: &EvidenceArtifact,
) -> bool {
    let Ok(Some(folded)) = fold_detailed(rows.to_vec()) else {
        return false;
    };
    let mut committed = turns
        .iter()
        .filter(|row| row.root == entry.target.root && row.ordinal == ordinal && !row.partial);
    folded.reservation.target == entry.target
        && folded.reservation.digest == entry.digest
        && !folded.terminal
        && folded.attached.as_deref() == Some(request)
        && matches!(
            (committed.next(), committed.next()),
            (Some(row), None) if row.artifact == *artifact
        )
}

/// What the durable receipt rows of one correlation prove to recovery about the operator
/// obligation of `node` that carries it. Judged only from a legally folded chain (any
/// ambiguity, a different attempt, or no rows keeps the obligation pending, as before):
///
/// * a chain that never reached `Attached` (`Recorded`, `Refused`, or `Unknown` without
///   `Attached`) proves non-dispatch, because dispatch requires the durable `Attached`
///   row to be written first (ordering of the row against the dispatch only; nothing is
///   claimed beyond that);
/// * a chain that ended `Replied` was fulfilled;
/// * a chain with `Attached` and no `Replied` is genuinely in flight or unknown and is
///   NOT proven settled.
///
/// Nothing is journaled by the caller; this only decides what is restored as pending.
pub(super) fn recovery_proves_settled(node: &AgentId, rows: Vec<EngageRow>) -> bool {
    let Ok(Some(folded)) = fold_detailed(rows) else {
        return false;
    };
    folded.reservation.target.attempt == *node
        && (folded.attached.is_none()
            || matches!(folded.reservation.status, LocalEngageStatus::Replied { .. }))
}

fn journal_unavailable(error: impl std::fmt::Debug) -> VisitError {
    VisitError::Storage(format!("visit journal unavailable: {error:?}"))
}

impl SessionHistory {
    /// An in-process binding only; restored attempts never acquire this proof.
    pub fn engage_live(&self, target: &LocalEngageTarget) -> bool {
        self.live_root(&target.attempt)
            .is_some_and(|root| root == target.root)
    }

    pub fn engage_cached_status(
        &self,
        target: &LocalEngageTarget,
        correlation: &CorrelationId,
    ) -> Option<LocalEngageStatus> {
        self.with_engagements(|ledger| {
            ledger
                .entries
                .get(correlation)
                .filter(|entry| &entry.target == target)
                .map(|entry| entry.status.clone())
        })
    }

    /// Explicit durable lookup. Incomplete prior-process receipts are unknown.
    pub async fn engage_status(
        &self,
        target: &LocalEngageTarget,
        correlation: &CorrelationId,
    ) -> Result<Option<LocalEngageStatus>, VisitError> {
        if let Some(status) = self.engage_cached_status(target, correlation) {
            return Ok(Some(status));
        }
        let entry = self.durable_engagement(correlation).await?;
        Ok(entry
            .filter(|entry| &entry.target == target)
            .map(|entry| entry.status))
    }

    async fn durable_engagement(
        &self,
        correlation: &CorrelationId,
    ) -> Result<Option<Reservation>, VisitError> {
        let mut backing = VisitBacking::default();
        let file = self
            .open_visit_journal(&mut backing)
            .map_err(journal_unavailable)?;
        let rows = self
            .journal
            .engagement_rows(file, correlation.clone())
            .await
            .map_err(|e| VisitError::Storage(e.to_string()))?;
        fold_receipts(rows)
    }

    async fn append_engagement(
        &self,
        correlation: &CorrelationId,
        entry: &Reservation,
        receipt: LocalEngageReceipt,
    ) -> Result<(), VisitError> {
        self.append_engagement_within(correlation, entry, receipt, MAX_VISIT_JOURNAL_BYTES)
            .await
    }

    /// Append one receipt through the bounded projection, refused (writing nothing) when
    /// the row would take the journal past `bound`.
    async fn append_engagement_within(
        &self,
        correlation: &CorrelationId,
        entry: &Reservation,
        receipt: LocalEngageReceipt,
        bound: usize,
    ) -> Result<(), VisitError> {
        self.journal
            .append_room_bounded(
                RoomEvent::LocalEngagement {
                    root: entry.target.root.clone(),
                    attempt: entry.target.attempt.clone(),
                    correlation: correlation.clone(),
                    digest: entry.digest,
                    receipt,
                },
                bound,
            )
            .await
            .map_err(|e| VisitError::Storage(e.to_string()))?;
        Ok(())
    }

    fn remember(&self, correlation: &CorrelationId, entry: &Reservation) {
        self.with_engagements(|ledger| {
            ledger.entries.insert(correlation.clone(), entry.clone());
        });
    }

    async fn available(&self, target: &LocalEngageTarget, registry: &dyn EngageRegistry) -> bool {
        self.engage_live(target)
            && registry.engage_target_available(&target.attempt).await
            && self.engage_live(target)
    }

    /// Persist intent before the one bus handoff. Duplicate IDs never resend.
    pub async fn engage_submit(
        &self,
        command: LocalEngageCommand,
        registry: &dyn EngageRegistry,
        bus: &dyn AgentMessageBus,
        writer: &CancellationToken,
    ) -> Result<LocalEngageStatus, VisitError> {
        let _write = self.writes.lock().await;
        if command.text.trim().is_empty()
            || command.text.len() > MAX_INSTRUCTION
            || command.correlation.0.is_empty()
            || command.correlation.0.len() > MAX_CORRELATION
        {
            return Err(VisitError::Denied);
        }
        let digest = hash_body(&command.text);
        let cached =
            self.with_engagements(|ledger| ledger.entries.get(&command.correlation).cloned());
        let previous = match cached {
            Some(value) => Some(value),
            None => self.durable_engagement(&command.correlation).await?,
        };
        if let Some(previous) = previous {
            return if previous.target == command.target && previous.digest == digest {
                Ok(previous.status)
            } else {
                Err(VisitError::Denied)
            };
        }
        if writer.is_cancelled() || !self.available(&command.target, registry).await {
            return Err(VisitError::Denied);
        }
        let full = self.with_engagements(|ledger| {
            ledger.entries.len() >= MAX_RECEIPTS
                || ledger.entries.values().any(|entry| {
                    entry.target.attempt == command.target.attempt && pending(&entry.status)
                })
        });
        if full {
            return Err(VisitError::Capacity);
        }
        let mut entry = Reservation {
            target: command.target.clone(),
            digest,
            status: LocalEngageStatus::Recorded,
        };
        let recorded_bound = MAX_VISIT_JOURNAL_BYTES - ENGAGE_SETTLE_HEADROOM;
        self.append_engagement_within(
            &command.correlation,
            &entry,
            LocalEngageReceipt::Recorded,
            recorded_bound,
        )
        .await?;
        self.remember(&command.correlation, &entry);
        if writer.is_cancelled() || !self.available(&command.target, registry).await {
            let refused = self
                .refuse_locked(&command.correlation, entry, LocalEngageRefusal::Unavailable)
                .await?;
            return Ok(refused.status);
        }
        let envelope = Envelope::new(
            MessageHeader {
                sender: AgentId::local_operator(),
                recipient: command.target.attempt.clone(),
                correlation_id: command.correlation.clone(),
                kind: MessageKind::PeerMessage,
                message_type: Default::default(),
                sequence: None,
                verified_peer_id: None,
            },
            AgentMessage::new(command.text),
        );
        // The custody grant is this exact attempt-and-root scope. The bus sends only from
        // inside it, at its final synchronous enqueue, so a withdrawal either lands first
        // (nothing is sent) or waits for the enqueue. Lock order: this `writes` guard, then
        // (inside the bus) node-registry and journal locks, and last the `State` leaf lock
        // taken by the gate, which is never held across an await.
        let target = &command.target;
        let custody =
            |enqueue: &mut dyn FnMut()| self.while_live(&target.attempt, &target.root, enqueue);
        let handoff = bus
            .deliver_operator_instruction(&target.attempt, envelope, writer, &custody)
            .await;
        if handoff.is_err() {
            let refused = self
                .refuse_locked(&command.correlation, entry, LocalEngageRefusal::Unavailable)
                .await?;
            return Ok(refused.status);
        }
        if !self.engage_live(&command.target) {
            // Custody was withdrawn after the enqueue: the message may still be consumed,
            // so the outcome is unknown, never Accepted. (An exclusive gate cannot close
            // this window; the runner's close settles whatever it still holds.)
            self.unknown_locked(&command.correlation, entry).await?;
            return Ok(LocalEngageStatus::Unknown);
        }
        entry.status = LocalEngageStatus::Accepted;
        self.remember(&command.correlation, &entry);
        Ok(entry.status)
    }

    fn matching_engagement(&self, delivery: &AgentDelivery) -> Option<Reservation> {
        let env = &delivery.envelope;
        if env.header.sender != AgentId::local_operator()
            || env.header.verified_peer_id.is_some()
            || env.header.kind != MessageKind::PeerMessage
        {
            return None;
        }
        let digest = hash_body(&env.body.content);
        self.with_engagements(|ledger| {
            ledger
                .entries
                .get(&env.header.correlation_id)
                .filter(|entry| {
                    entry.target.attempt == env.header.recipient && entry.digest == digest
                })
                .cloned()
        })
    }

    /// Recognition survives root withdrawal so a stale reservation cannot fall
    /// through into the ordinary relay path.
    pub fn engage_matches(&self, delivery: &AgentDelivery) -> bool {
        self.matching_engagement(delivery).is_some()
    }

    /// Recheck the exact reservation immediately before provider dispatch.
    pub fn engage_still_live(&self, delivery: &AgentDelivery) -> bool {
        self.matching_engagement(delivery).is_some_and(|entry| {
            matches!(entry.status, LocalEngageStatus::Attached { .. })
                && self.engage_live(&entry.target)
        })
    }

    /// Durably mark the exact frozen request before dispatch. A failed append is
    /// settled here as Unknown: its outcome is uncertain, so the caller must not
    /// follow it with a Refused row that could contradict a durable Attached row.
    pub async fn engage_attach(
        &self,
        delivery: &AgentDelivery,
        request: String,
    ) -> Result<(), VisitError> {
        let _write = self.writes.lock().await;
        let mut entry = self
            .matching_engagement(delivery)
            .ok_or(VisitError::Denied)?;
        if request.is_empty()
            || request.len() > MAX_REQUEST
            || !self.engage_live(&entry.target)
            || !matches!(
                entry.status,
                LocalEngageStatus::Recorded | LocalEngageStatus::Accepted
            )
        {
            return Err(VisitError::Denied);
        }
        let correlation = &delivery.envelope.header.correlation_id;
        let receipt = LocalEngageReceipt::Attached {
            request: request.clone(),
        };
        if let Err(error) = self.append_engagement(correlation, &entry, receipt).await {
            // Unknown is valid after both Recorded and Attached; if this append
            // fails too, recovery still reads the unresolved prefix as Unknown.
            let _ = self.unknown_locked(correlation, entry).await;
            return Err(error);
        }
        entry.status = LocalEngageStatus::Attached { request };
        self.remember(correlation, &entry);
        Ok(())
    }

    pub async fn engage_refuse(
        &self,
        delivery: &AgentDelivery,
        reason: LocalEngageRefusal,
    ) -> Result<(), VisitError> {
        let _write = self.writes.lock().await;
        let entry = self
            .matching_engagement(delivery)
            .ok_or(VisitError::Denied)?;
        self.refuse_locked(&delivery.envelope.header.correlation_id, entry, reason)
            .await?;
        Ok(())
    }

    // A refused status is visible only after its durable append succeeds.
    // The temporary unknown also releases capacity if the append is interrupted.
    async fn refuse_locked(
        &self,
        correlation: &CorrelationId,
        mut entry: Reservation,
        reason: LocalEngageRefusal,
    ) -> Result<Reservation, VisitError> {
        if !matches!(
            entry.status,
            LocalEngageStatus::Recorded | LocalEngageStatus::Accepted
        ) {
            return Err(VisitError::Denied);
        }
        entry.status = LocalEngageStatus::Unknown;
        self.remember(correlation, &entry);
        self.append_engagement(correlation, &entry, LocalEngageReceipt::Refused { reason })
            .await?;
        entry.status = LocalEngageStatus::Refused { reason };
        self.remember(correlation, &entry);
        Ok(entry)
    }

    // Caller holds writes. Update memory first: a failed journal append must
    // not leave an unresolved slot or claim a definitive provider outcome.
    async fn unknown_locked(
        &self,
        correlation: &CorrelationId,
        mut entry: Reservation,
    ) -> Result<(), VisitError> {
        if !pending(&entry.status) {
            return Err(VisitError::Denied);
        }
        entry.status = LocalEngageStatus::Unknown;
        self.remember(correlation, &entry);
        self.append_engagement(correlation, &entry, LocalEngageReceipt::Unknown)
            .await
    }

    pub async fn engage_unknown(&self, delivery: &AgentDelivery) -> Result<(), VisitError> {
        let _write = self.writes.lock().await;
        let entry = self
            .matching_engagement(delivery)
            .ok_or(VisitError::Denied)?;
        self.unknown_locked(&delivery.envelope.header.correlation_id, entry)
            .await
    }

    /// Closing a runner never leaves a reservation looking deliverable. This
    /// includes a submit interrupted during handoff and a runner panic.
    pub async fn engage_attempt_closed(&self, attempt: &AgentId) -> Result<(), VisitError> {
        let _write = self.writes.lock().await;
        let entries: Vec<_> = self.with_engagements(|ledger| {
            ledger
                .entries
                .iter()
                .filter(|(_, entry)| &entry.target.attempt == attempt && pending(&entry.status))
                .map(|(id, entry)| (id.clone(), entry.clone()))
                .collect()
        });
        let mut failure = None;
        for (id, entry) in entries {
            if let Err(error) = self.unknown_locked(&id, entry).await {
                failure.get_or_insert(error);
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Settle only against the exact already-committed private Visit turn. The reply and
    /// the discharge of the operator obligation it fulfils are committed together, under
    /// the registry's terminal-accounting exclusion (see
    /// [`EngageRegistry::engage_settle_reply`]).
    pub async fn engage_reply(
        &self,
        delivery: &AgentDelivery,
        request: &str,
        ordinal: u32,
        text: &str,
        registry: &dyn EngageRegistry,
    ) -> Result<(), VisitError> {
        let _write = self.writes.lock().await;
        let mut entry = self
            .matching_engagement(delivery)
            .ok_or(VisitError::Denied)?;
        let attached = matches!(
            &entry.status,
            LocalEngageStatus::Attached { request: attached } if attached == request
        );
        if !attached {
            return Err(VisitError::Denied);
        }
        let correlation = &delivery.envelope.header.correlation_id;
        // A prefix that is not a clean `Attached` for this request cannot be extended: no
        // further row is appended after it (it could contradict a durable terminal row).
        let mut prefix_bad = false;
        let evidence = async {
            let mut backing = VisitBacking::default();
            let file = self
                .open_visit_journal(&mut backing)
                .map_err(journal_unavailable)?;
            let (receipts, turns) = self
                .journal
                .engagement_evidence(file, correlation.clone(), entry.target.attempt.clone())
                .await
                .map_err(|e| VisitError::Storage(e.to_string()))?;
            // The durable rows must end in exactly `Attached` for this request.
            let folded = fold_detailed(receipts).inspect_err(|_| prefix_bad = true)?;
            let prefix_holds = folded.is_some_and(|f| {
                f.reservation.target == entry.target
                    && f.reservation.digest == entry.digest
                    && !f.terminal
                    && f.attached.as_deref() == Some(request)
            });
            if !prefix_holds {
                prefix_bad = true;
                return Err(VisitError::Denied);
            }
            let mut committed = turns.into_iter().filter(|row| {
                row.root == entry.target.root && row.ordinal == ordinal && !row.partial
            });
            let artifact = committed.next().ok_or(VisitError::Denied)?.artifact;
            if committed.next().is_some() {
                return Err(VisitError::Denied);
            }
            let body: TurnArtifact = self
                .body(&artifact, &entry.target.attempt, &mut backing)
                .await
                .map_err(|_| VisitError::Denied)?;
            if !body.matches_reply(&entry.target.attempt, &entry.target.root, ordinal)
                || body.turn.public_text != text
            {
                return Err(VisitError::Denied);
            }
            Ok(artifact)
        }
        .await;
        let artifact = match evidence {
            Ok(artifact) => artifact,
            Err(error) => {
                if prefix_bad {
                    entry.status = LocalEngageStatus::Unknown;
                    self.remember(correlation, &entry);
                } else {
                    let _ = self.unknown_locked(correlation, entry).await;
                }
                return Err(error);
            }
        };
        // The predecessor is checked again atomically at the append boundary, on the
        // projection the append itself validated, before anything is written.
        let replied = RoomEvent::LocalEngagement {
            root: entry.target.root.clone(),
            attempt: entry.target.attempt.clone(),
            correlation: correlation.clone(),
            digest: entry.digest,
            receipt: LocalEngageReceipt::Replied {
                request: request.to_owned(),
                ordinal,
                artifact: artifact.clone(),
            },
        };
        let (predecessor, settled_request, cited) =
            (entry.clone(), request.to_owned(), artifact.clone());
        // The checked `Replied` row and the obligation's discharge are ONE journal line,
        // written while the registry's terminal accounting is excluded: either the kill
        // accounted first (nothing is written and no `Replied` is published) or the reply
        // and its discharge are both durable before the kill can see the obligation.
        let discharged = JournalRecord::ObligationDischarged {
            node: entry.target.attempt.clone(),
            correlation_id: correlation.clone(),
        };
        let journal = &self.journal;
        let (attempt, settled_correlation) = (entry.target.attempt.clone(), correlation.clone());
        let commit = Box::pin(async move {
            journal
                .append_room_bounded_checked(
                    replied,
                    vec![discharged],
                    MAX_VISIT_JOURNAL_BYTES,
                    settled_correlation,
                    attempt,
                    move |rows, turns| {
                        settles_reply(rows, turns, &predecessor, &settled_request, ordinal, &cited)
                    },
                )
                .await
                .map(drop)
                .map_err(|error| VisitError::Storage(error.to_string()))
        });
        let appended = registry
            .engage_settle_reply(&entry.target.attempt, correlation, commit)
            .await;
        if let Err(error) = appended {
            // The append outcome itself may be uncertain; don't append a
            // contradictory terminal row if the reply made it to disk.
            entry.status = LocalEngageStatus::Unknown;
            self.remember(correlation, &entry);
            return Err(error);
        }
        entry.status = LocalEngageStatus::Replied {
            request: request.to_owned(),
            ordinal,
            artifact,
        };
        self.remember(correlation, &entry);
        Ok(())
    }

    /// Read a correlated reply only through the existing verified artifact owner. The
    /// backing is built the way a Visit read builds it: the journal revision first, then
    /// the bounded, authenticated revisions of the reply artifact. The cached or restored
    /// `Replied` status is only a claim: the complete receipt rows of this correlation, read
    /// from the same projection snapshot as the turn rows, must fold to exactly that status,
    /// and the turn artifact must pass the Visit turn validator.
    pub async fn engage_reply_detail(
        &self,
        target: &LocalEngageTarget,
        correlation: &CorrelationId,
    ) -> Result<Option<LocalEngageReply>, VisitError> {
        let Some(claimed) = self.engage_status(target, correlation).await? else {
            return Ok(None);
        };
        let LocalEngageStatus::Replied {
            ordinal, artifact, ..
        } = &claimed
        else {
            return Ok(None);
        };
        let mut backing = VisitBacking::default();
        let file = self
            .open_visit_journal(&mut backing)
            .map_err(journal_unavailable)?;
        let (receipts, turns) = self
            .journal
            .engagement_evidence(file, correlation.clone(), target.attempt.clone())
            .await
            .map_err(|e| VisitError::Storage(e.to_string()))?;
        let settled = fold_receipts(receipts)?
            .filter(|entry| entry.target == *target)
            .map(|entry| entry.status);
        if settled.as_ref() != Some(&claimed) {
            return Err(VisitError::Denied);
        }
        let mut committed = turns
            .iter()
            .filter(|row| row.root == target.root && row.ordinal == *ordinal && !row.partial);
        let row = committed.next().ok_or(VisitError::Denied)?;
        let expires_at_ms = Self::deadline(row.stamp_ms);
        if committed.next().is_some()
            || row.artifact != *artifact
            || Self::check_expiry(expires_at_ms).is_some()
        {
            return Err(VisitError::Denied);
        }
        let body: TurnArtifact = self
            .body(artifact, &target.attempt, &mut backing)
            .await
            .map_err(|_| VisitError::Denied)?;
        // A backing that moved while it was read is a transient condition (a normal
        // checkpoint append, say), not proof against the reply: say so, so the caller can
        // read again. Nothing read is returned either way.
        if Self::check_backing(&backing).is_some() {
            return Err(VisitError::Changed);
        }
        if !body.matches_reply(&target.attempt, &target.root, *ordinal) {
            return Err(VisitError::Denied);
        }
        Ok(Some(LocalEngageReply {
            text: body.turn.public_text,
            backing,
            expires_at_ms,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::NodeJournal;
    use super::*;
    use crate::adapters::artifact::FileSystemArtifactStore;
    use crate::domain::models::node_journal::JournalRecord;
    use crate::domain::models::orchestration_room::HostBinding;
    use crate::domain::models::{DeliveryDisposition, DeliveryMode};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Rig {
        _dir: tempfile::TempDir,
        journal: Arc<NodeJournal>,
        store: Arc<FileSystemArtifactStore>,
        host: HostBinding,
        history: SessionHistory,
    }

    async fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(NodeJournal::open_workspace(dir.path()).await.unwrap());
        let store = Arc::new(FileSystemArtifactStore::new(dir.path()));
        let host = HostBinding::new("host", "workspace");
        let history = SessionHistory::new(journal.clone(), store.clone(), host.clone());
        Rig {
            _dir: dir,
            journal,
            store,
            host,
            history,
        }
    }

    impl Rig {
        /// A new process over the same journal and artifacts: no in-memory ledger.
        fn restarted(&self) -> SessionHistory {
            SessionHistory::new(self.journal.clone(), self.store.clone(), self.host.clone())
        }
    }

    fn seed(history: &SessionHistory, id: &CorrelationId, entry: Reservation) {
        history.with_engagements(|ledger| ledger.entries.insert(id.clone(), entry));
    }

    fn delivery(
        target: &LocalEngageTarget,
        id: &CorrelationId,
        text: &str,
        disposition: DeliveryDisposition,
    ) -> AgentDelivery {
        AgentDelivery::new(
            Envelope::new(
                MessageHeader {
                    sender: AgentId::local_operator(),
                    recipient: target.attempt.clone(),
                    correlation_id: id.clone(),
                    kind: MessageKind::PeerMessage,
                    message_type: Default::default(),
                    sequence: None,
                    verified_peer_id: None,
                },
                AgentMessage::new(text),
            ),
            DeliveryMode::Aside,
            disposition,
        )
    }

    fn reservation(
        target: &LocalEngageTarget,
        text: &str,
        status: LocalEngageStatus,
    ) -> Reservation {
        Reservation {
            target: target.clone(),
            digest: hash_body(text),
            status,
        }
    }

    fn engagement_rows(raw: &str, id: &CorrelationId) -> usize {
        raw.lines()
            .filter_map(|line| {
                serde_json::from_str::<crate::domain::models::JournalEntry>(line).ok()
            })
            .filter(|entry| {
                matches!(
                    &entry.record,
                    JournalRecord::Room(RoomEvent::LocalEngagement { correlation, .. })
                        if correlation == id
                )
            })
            .count()
    }

    /// A recovered or duplicate submit must be answered from the ledger alone.
    struct NoHandoff;

    #[async_trait::async_trait]
    impl AgentMessageBus for NoHandoff {
        async fn deliver(
            &self,
            _to: &AgentId,
            _env: Envelope<AgentMessage>,
        ) -> Result<crate::domain::models::DeliveryOutcome, crate::domain::ports::DeliveryError>
        {
            panic!("an engagement never uses the ordinary relay");
        }

        async fn deliver_operator_instruction(
            &self,
            _to: &AgentId,
            _env: Envelope<AgentMessage>,
            _writer: &CancellationToken,
            _custody: &(dyn for<'a> Fn(&'a mut (dyn FnMut() + 'a)) -> bool + Send + Sync),
        ) -> Result<crate::domain::models::DeliveryOutcome, crate::domain::ports::DeliveryError>
        {
            panic!("a known correlation is never handed off again");
        }
    }

    /// A registry that answers every availability question the same way.
    struct Registry(bool);

    #[async_trait::async_trait]
    impl EngageRegistry for Registry {
        async fn engage_target_available(&self, _attempt: &AgentId) -> bool {
            self.0
        }

        async fn engage_settle_reply<'a>(
            &self,
            _attempt: &AgentId,
            _correlation: &CorrelationId,
            commit: futures::future::BoxFuture<'a, Result<(), VisitError>>,
        ) -> Result<(), VisitError> {
            commit.await
        }
    }

    /// A bus that, like the production one, sends only from inside the custody gate.
    /// `before` runs after the (modelled) obligation I/O and ahead of the enqueue; `after`
    /// runs once the message is enqueued, before the handoff returns.
    struct GateBus<'a> {
        before: &'a (dyn Fn() + Send + Sync),
        after: &'a (dyn Fn() + Send + Sync),
        enqueued: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl AgentMessageBus for GateBus<'_> {
        async fn deliver(
            &self,
            _to: &AgentId,
            _env: Envelope<AgentMessage>,
        ) -> Result<crate::domain::models::DeliveryOutcome, crate::domain::ports::DeliveryError>
        {
            panic!("an engagement never uses the ordinary relay");
        }

        async fn deliver_operator_instruction(
            &self,
            _to: &AgentId,
            _env: Envelope<AgentMessage>,
            _writer: &CancellationToken,
            custody: &(dyn for<'a> Fn(&'a mut (dyn FnMut() + 'a)) -> bool + Send + Sync),
        ) -> Result<crate::domain::models::DeliveryOutcome, crate::domain::ports::DeliveryError>
        {
            (self.before)();
            let mut sent = false;
            custody(&mut || {
                sent = true;
                self.enqueued.fetch_add(1, Ordering::SeqCst);
            });
            (self.after)();
            if sent {
                Ok(crate::domain::models::DeliveryOutcome::Accepted)
            } else {
                Err(crate::domain::ports::DeliveryError::Refused(
                    crate::domain::models::RefuseReason::Unavailable,
                ))
            }
        }
    }

    fn engage_command(target: &LocalEngageTarget, id: &str) -> LocalEngageCommand {
        LocalEngageCommand {
            target: target.clone(),
            correlation: CorrelationId::new(id),
            text: "private instruction".into(),
        }
    }

    /// What `engage_submit` leaves after a successful handoff: a durable `Recorded` row and
    /// an `Accepted` entry in memory.
    async fn accepted(
        history: &SessionHistory,
        target: &LocalEngageTarget,
        id: &CorrelationId,
        text: &str,
    ) {
        let entry = reservation(target, text, LocalEngageStatus::Recorded);
        history
            .append_engagement(id, &entry, LocalEngageReceipt::Recorded)
            .await
            .unwrap();
        let status = LocalEngageStatus::Accepted;
        seed(history, id, Reservation { status, ..entry });
    }

    #[tokio::test]
    async fn exact_reservation_and_recovery_are_not_replayed() {
        let rig = rig().await;
        let history = &rig.history;
        let target = LocalEngageTarget {
            root: "root-a".into(),
            attempt: AgentId::new(),
        };
        let id = CorrelationId::new("exact-id");
        history.begin(&target.root, &target.attempt).unwrap();
        let entry = reservation(&target, "private instruction", LocalEngageStatus::Recorded);
        history
            .append_engagement(&id, &entry, LocalEngageReceipt::Recorded)
            .await
            .unwrap();
        seed(history, &id, entry);
        let env = delivery(
            &target,
            &id,
            "private instruction",
            DeliveryDisposition::MayRefuse,
        );
        assert!(history.engage_matches(&env));
        assert!(!history.engage_matches(&delivery(
            &target,
            &id,
            "different",
            DeliveryDisposition::MayRefuse
        )));
        assert!(!history.engage_live(&LocalEngageTarget {
            root: "other".into(),
            attempt: target.attempt.clone()
        }));
        history
            .engage_attach(&env, "request-1".into())
            .await
            .unwrap();
        assert!(
            history
                .engage_attach(&env, "request-2".into())
                .await
                .is_err()
        );
        history.forget(&target.attempt);
        assert!(history.engage_matches(&env));
        let recovered = rig.restarted();
        assert_eq!(
            recovered.engage_status(&target, &id).await.unwrap(),
            Some(LocalEngageStatus::Unknown)
        );
        assert!(!recovered.engage_live(&target));
    }

    #[tokio::test]
    async fn reply_requires_exact_committed_private_turn() {
        let rig = rig().await;
        let history = &rig.history;
        let target = LocalEngageTarget {
            root: "root-a".into(),
            attempt: AgentId::new(),
        };
        let id = CorrelationId::new("reply-id");
        history.begin(&target.root, &target.attempt).unwrap();
        accepted(history, &target, &id, "instruction").await;
        let env = delivery(&target, &id, "instruction", DeliveryDisposition::MayRefuse);
        history.engage_attach(&env, "request".into()).await.unwrap();
        history
            .record_turn(&target.attempt, &AgentId::root(), 1, &[], "private reply")
            .await
            .unwrap();
        assert!(
            history
                .engage_reply(&env, "other", 1, "private reply", &Registry(true))
                .await
                .is_err()
        );
        assert!(
            history
                .engage_reply(&env, "other", 1, "different", &Registry(true))
                .await
                .is_err()
        );
        history
            .engage_reply(&env, "request", 1, "private reply", &Registry(true))
            .await
            .unwrap();
        let reply = history
            .engage_reply_detail(&target, &id)
            .await
            .unwrap()
            .expect("the settled reply is readable");
        assert_eq!(reply.text, "private reply");
        let raw = tokio::fs::read_to_string(history.journal.path())
            .await
            .unwrap();
        assert!(!raw.contains("private reply"));
        assert!(!raw.contains("instruction"));
    }

    #[tokio::test]
    async fn missing_reply_and_closing_attempt_release_as_unknown() {
        let rig = rig().await;
        let history = &rig.history;
        let target = LocalEngageTarget {
            root: "root".into(),
            attempt: AgentId::new(),
        };
        let id = CorrelationId::new("id");
        history.begin(&target.root, &target.attempt).unwrap();
        let entry = reservation(&target, "private", LocalEngageStatus::Recorded);
        history
            .append_engagement(&id, &entry, LocalEngageReceipt::Recorded)
            .await
            .unwrap();
        seed(history, &id, entry);
        let delivery = delivery(&target, &id, "private", DeliveryDisposition::MayRefuse);
        history
            .engage_attach(&delivery, "request".into())
            .await
            .unwrap();
        assert!(
            history
                .engage_refuse(&delivery, LocalEngageRefusal::Interrupted)
                .await
                .is_err()
        );
        assert!(
            history
                .engage_reply(&delivery, "request", 1, "uncommitted", &Registry(true))
                .await
                .is_err()
        );
        assert_eq!(
            history.engage_cached_status(&target, &id),
            Some(LocalEngageStatus::Unknown)
        );
        history
            .engage_attempt_closed(&target.attempt)
            .await
            .unwrap();
        assert_eq!(
            rig.restarted().engage_status(&target, &id).await.unwrap(),
            Some(LocalEngageStatus::Unknown)
        );
    }

    #[tokio::test]
    async fn uncertain_attach_append_settles_unknown_without_a_contradictory_refusal() {
        let rig = rig().await;
        let history = &rig.history;
        let target = LocalEngageTarget {
            root: "root".into(),
            attempt: AgentId::new(),
        };
        let id = CorrelationId::new("uncertain-attach");
        history.begin(&target.root, &target.attempt).unwrap();
        let entry = reservation(&target, "private", LocalEngageStatus::Recorded);
        history
            .append_engagement(&id, &entry, LocalEngageReceipt::Recorded)
            .await
            .unwrap();
        seed(
            history,
            &id,
            Reservation {
                status: LocalEngageStatus::Accepted,
                ..entry.clone()
            },
        );
        let delivery = delivery(&target, &id, "private", DeliveryDisposition::MustReport);

        // Every journal read/append fails while a directory occupies its path.
        let path = rig.journal.path().to_path_buf();
        let saved = path.with_extension("saved");
        std::fs::rename(&path, &saved).unwrap();
        std::fs::create_dir(&path).unwrap();
        let attached = history.engage_attach(&delivery, "request".into()).await;
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&saved, &path).unwrap();
        assert!(matches!(attached, Err(VisitError::Storage(_))));
        assert_eq!(
            history.engage_cached_status(&target, &id),
            Some(LocalEngageStatus::Unknown)
        );
        assert!(!history.engage_still_live(&delivery));

        // An append can fail after its bytes are durable (e.g. a failed fsync).
        history
            .append_engagement(
                &id,
                &entry,
                LocalEngageReceipt::Attached {
                    request: "request".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            history
                .engage_refuse(&delivery, LocalEngageRefusal::Unavailable)
                .await
                .is_err()
        );
        history
            .engage_attempt_closed(&target.attempt)
            .await
            .unwrap();
        assert_eq!(
            rig.restarted().engage_status(&target, &id).await.unwrap(),
            Some(LocalEngageStatus::Unknown)
        );
    }

    #[tokio::test]
    async fn recorded_intent_after_restart_is_unknown_and_never_handed_off_again() {
        let rig = rig().await;
        let target = LocalEngageTarget {
            root: "root".into(),
            attempt: AgentId::new(),
        };
        let id = CorrelationId::new("recorded-before-exit");
        let text = "private instruction";
        let crashed = rig.restarted();
        let entry = reservation(&target, text, LocalEngageStatus::Recorded);
        crashed
            .append_engagement(&id, &entry, LocalEngageReceipt::Recorded)
            .await
            .unwrap();
        drop(crashed);

        let recovered = rig.restarted();
        recovered.begin(&target.root, &target.attempt).unwrap();
        assert_eq!(
            recovered.engage_status(&target, &id).await.unwrap(),
            Some(LocalEngageStatus::Unknown)
        );
        let registry = Registry(true);
        let writer = CancellationToken::new();
        let command = LocalEngageCommand {
            target: target.clone(),
            correlation: id.clone(),
            text: text.into(),
        };
        assert_eq!(
            recovered
                .engage_submit(command.clone(), &registry, &NoHandoff, &writer)
                .await
                .unwrap(),
            LocalEngageStatus::Unknown
        );
        assert_eq!(
            recovered
                .engage_submit(command.clone(), &registry, &NoHandoff, &writer)
                .await
                .unwrap(),
            LocalEngageStatus::Unknown
        );
        let changed = LocalEngageCommand {
            text: "another instruction".into(),
            ..command
        };
        assert!(
            recovered
                .engage_submit(changed, &registry, &NoHandoff, &writer)
                .await
                .is_err()
        );
        assert!(
            !recovered.engage_matches(&delivery(
                &target,
                &id,
                text,
                DeliveryDisposition::MustReport
            )),
            "no live reservation is rebuilt"
        );
        let raw = tokio::fs::read_to_string(rig.journal.path()).await.unwrap();
        assert_eq!(
            engagement_rows(&raw, &id),
            1,
            "lookups and duplicate submits append nothing"
        );
    }

    /// A VALID journal one byte above the Visit scan budget (a real, padded row, so the
    /// failure can only be the cap and never a parse error) fails the submit closed: the
    /// cap error, no append, no handoff.
    #[tokio::test]
    async fn submit_over_the_journal_bound_fails_with_the_scan_budget_before_any_append() {
        let rig = rig().await;
        let history = &rig.history;
        let target = LocalEngageTarget {
            root: "root".into(),
            attempt: AgentId::new(),
        };
        history.begin(&target.root, &target.attempt).unwrap();
        let path = rig.journal.path().to_path_buf();
        let bound = MAX_VISIT_JOURNAL_BYTES + 1;
        let padding = |alias: String| JournalRecord::Successor {
            predecessor: AgentId::from_validated("pad-a"),
            successor: AgentId::from_validated("pad-b"),
            alias,
        };
        let bare =
            crate::domain::models::JournalEntry::new(1, padding(String::new()), 1_700_000_000_000);
        let bare = serde_json::to_vec(&bare).unwrap().len() + 1;
        rig.journal
            .append(padding("a".repeat(bound - bare)))
            .await
            .unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), bound as u64);
        assert_eq!(
            rig.journal.load().await.unwrap().len(),
            1,
            "the journal parses"
        );
        let command = engage_command(&target, "over-the-bound");
        let result = history
            .engage_submit(
                command.clone(),
                &Registry(true),
                &NoHandoff,
                &CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(&result, Err(VisitError::Storage(message)) if message.contains("scan budget")),
            "{result:?}"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            bound as u64,
            "no append"
        );
        assert_eq!(
            history.engage_cached_status(&target, &command.correlation),
            None
        );
    }

    #[tokio::test]
    async fn a_reply_backing_goes_stale_when_its_artifact_or_the_journal_is_replaced() {
        let rig = rig().await;
        let history = &rig.history;
        let target = LocalEngageTarget {
            root: "root-a".into(),
            attempt: AgentId::new(),
        };
        let id = CorrelationId::new("backing-id");
        history.begin(&target.root, &target.attempt).unwrap();
        accepted(history, &target, &id, "instruction").await;
        let env = delivery(&target, &id, "instruction", DeliveryDisposition::MayRefuse);
        history.engage_attach(&env, "request".into()).await.unwrap();
        history
            .record_turn(&target.attempt, &AgentId::root(), 1, &[], "private reply")
            .await
            .unwrap();
        history
            .engage_reply(&env, "request", 1, "private reply", &Registry(true))
            .await
            .unwrap();

        let reply = history
            .engage_reply_detail(&target, &id)
            .await
            .unwrap()
            .unwrap();
        assert!(SessionHistory::check_backing(&reply.backing).is_none());
        // A later row replaces the journal revision.
        rig.journal
            .append_room(RoomEvent::LocalEngagement {
                root: "other".into(),
                attempt: AgentId::new(),
                correlation: CorrelationId::new("later"),
                digest: hash_body("later"),
                receipt: LocalEngageReceipt::Recorded,
            })
            .await
            .unwrap();
        assert!(SessionHistory::check_backing(&reply.backing).is_some());

        // A fresh read captures the new revision; replacing the artifact body breaks it.
        let reply = history
            .engage_reply_detail(&target, &id)
            .await
            .unwrap()
            .unwrap();
        assert!(SessionHistory::check_backing(&reply.backing).is_none());
        let artifact = match history.engage_cached_status(&target, &id) {
            Some(LocalEngageStatus::Replied { artifact, .. }) => artifact,
            other => panic!("not settled: {other:?}"),
        };
        let body = rig.store.root().join(artifact.id.as_str()).join("body");
        let bytes = std::fs::read(&body).unwrap();
        std::fs::remove_file(&body).unwrap();
        std::fs::write(&body, bytes).unwrap();
        assert!(SessionHistory::check_backing(&reply.backing).is_some());
    }

    #[tokio::test]
    async fn a_partial_turn_never_settles_a_reply() {
        let rig = rig().await;
        let history = &rig.history;
        let target = LocalEngageTarget {
            root: "root-a".into(),
            attempt: AgentId::new(),
        };
        let id = CorrelationId::new("partial-id");
        history.begin(&target.root, &target.attempt).unwrap();
        accepted(history, &target, &id, "instruction").await;
        let env = delivery(&target, &id, "instruction", DeliveryDisposition::MayRefuse);
        history.engage_attach(&env, "request".into()).await.unwrap();
        // Over the text bound the committed row is partial, so it is not the exact reply,
        // even when the caller names exactly the text that was stored.
        let long = "x".repeat(20 * 1024);
        let stored = &long[..16 * 1024];
        history
            .record_turn(&target.attempt, &AgentId::root(), 1, &[], &long)
            .await
            .unwrap();
        assert!(
            history
                .engage_reply(&env, "request", 1, stored, &Registry(true))
                .await
                .is_err()
        );
        assert_eq!(
            history.engage_cached_status(&target, &id),
            Some(LocalEngageStatus::Unknown)
        );
    }

    /// A started attempt whose reservation is accepted and attached, as after a handoff.
    async fn attached(request: &str) -> (Rig, LocalEngageTarget, CorrelationId, AgentDelivery) {
        let rig = rig().await;
        let target = LocalEngageTarget {
            root: "root-a".into(),
            attempt: AgentId::new(),
        };
        let id = CorrelationId::new("attached-id");
        rig.history.begin(&target.root, &target.attempt).unwrap();
        accepted(&rig.history, &target, &id, "instruction").await;
        let env = delivery(&target, &id, "instruction", DeliveryDisposition::MayRefuse);
        rig.history
            .engage_attach(&env, request.into())
            .await
            .unwrap();
        (rig, target, id, env)
    }

    /// A settled reply: durable Recorded, Attached and Replied rows, with `Replied` cached.
    async fn settled_reply() -> (Rig, LocalEngageTarget, CorrelationId) {
        let (rig, target, id, env) = attached("request").await;
        rig.history
            .record_turn(&target.attempt, &AgentId::root(), 1, &[], "private reply")
            .await
            .unwrap();
        rig.history
            .engage_reply(&env, "request", 1, "private reply", &Registry(true))
            .await
            .unwrap();
        (rig, target, id)
    }

    /// A hand-made turn body; `version` is omitted (a legacy body) when `None`.
    fn turn_body(
        attempt: &AgentId,
        root: &str,
        ordinal: u32,
        tools: usize,
        text: &str,
        version: Option<u32>,
    ) -> serde_json::Value {
        let mut body = serde_json::json!({
            "attempt": attempt,
            "root": root,
            "turn": {
                "ordinal": ordinal,
                "tool_names": vec!["tool"; tools],
                "public_text": text,
            },
        });
        if let Some(version) = version {
            body["version"] = version.into();
        }
        body
    }

    /// Store a hand-made turn body and journal its row, bypassing `record_turn`'s own checks.
    async fn forge_turn(
        rig: &Rig,
        target: &LocalEngageTarget,
        ordinal: u32,
        body: serde_json::Value,
    ) -> EvidenceArtifact {
        let bytes = serde_json::to_vec(&body).unwrap();
        let artifact = rig.history.put(&target.attempt, &bytes).await.unwrap();
        rig.journal
            .append_room_bounded(
                RoomEvent::VisitTurnRecorded {
                    root: target.root.clone(),
                    attempt: target.attempt.clone(),
                    ordinal,
                    artifact: artifact.clone(),
                    partial: false,
                },
                MAX_VISIT_JOURNAL_BYTES,
            )
            .await
            .unwrap();
        artifact
    }

    /// ENG-05: the cached `Replied` is only a claim. Any extra or contradictory receipt row
    /// of the correlation makes the detail fail closed, including a duplicate `Replied` that
    /// a last-row check cannot tell from the settled one.
    #[tokio::test]
    async fn contradictory_receipt_rows_fail_the_detail_closed_despite_a_cached_reply() {
        for name in [
            "refused after replied",
            "a second replied",
            "changed digest",
        ] {
            let (rig, target, id) = settled_reply().await;
            let history = &rig.history;
            let control = history.engage_reply_detail(&target, &id).await;
            assert!(
                matches!(control, Ok(Some(_))),
                "{name}: control {control:?}"
            );
            let Some(LocalEngageStatus::Replied {
                request,
                ordinal,
                artifact,
            }) = history.engage_cached_status(&target, &id)
            else {
                panic!("{name}: the reply is not settled");
            };
            let same = reservation(&target, "instruction", LocalEngageStatus::Unknown);
            let (entry, receipt) = match name {
                "refused after replied" => (
                    same,
                    LocalEngageReceipt::Refused {
                        reason: LocalEngageRefusal::Unavailable,
                    },
                ),
                "a second replied" => (
                    same,
                    LocalEngageReceipt::Replied {
                        request,
                        ordinal,
                        artifact,
                    },
                ),
                _ => (
                    reservation(&target, "another instruction", LocalEngageStatus::Unknown),
                    LocalEngageReceipt::Unknown,
                ),
            };
            history
                .append_engagement(&id, &entry, receipt)
                .await
                .unwrap();
            assert!(
                matches!(
                    history.engage_cached_status(&target, &id),
                    Some(LocalEngageStatus::Replied { .. })
                ),
                "{name}: the cache still claims Replied"
            );
            let result = history.engage_reply_detail(&target, &id).await;
            assert!(
                matches!(result, Err(VisitError::Denied)),
                "{name}: {result:?}"
            );
        }
    }

    /// ENG-05: the reply path validates the turn body with the Visit turn validator: version,
    /// attempt, root, ordinal, text and tool bounds, and the cap slot.
    #[tokio::test]
    async fn reply_refuses_a_turn_artifact_that_fails_the_visit_validator() {
        const CAP_SLOT: u32 = 128;
        for name in [
            "control: a legacy body",
            "unknown version",
            "other attempt",
            "other root",
            "payload ordinal",
            "oversize text",
            "too many tools",
            "cap slot",
        ] {
            let (rig, target, id, env) = attached("request").await;
            let text = match name {
                "oversize text" => "x".repeat(16 * 1024 + 1),
                "cap slot" => String::new(),
                _ => "private reply".to_string(),
            };
            let (ordinal, body) = match name {
                "unknown version" => (
                    1,
                    turn_body(&target.attempt, &target.root, 1, 0, &text, Some(2)),
                ),
                "other attempt" => (
                    1,
                    turn_body(&AgentId::new(), &target.root, 1, 0, &text, None),
                ),
                "other root" => (
                    1,
                    turn_body(&target.attempt, "other-root", 1, 0, &text, None),
                ),
                "payload ordinal" => (
                    1,
                    turn_body(&target.attempt, &target.root, 2, 0, &text, None),
                ),
                "too many tools" => (
                    1,
                    turn_body(&target.attempt, &target.root, 1, 33, &text, None),
                ),
                "cap slot" => (
                    CAP_SLOT,
                    turn_body(&target.attempt, &target.root, CAP_SLOT, 0, &text, None),
                ),
                _ => (
                    1,
                    turn_body(&target.attempt, &target.root, 1, 0, &text, None),
                ),
            };
            forge_turn(&rig, &target, ordinal, body).await;
            let history = &rig.history;
            let settled = history
                .engage_reply(&env, "request", ordinal, &text, &Registry(true))
                .await;
            if name.starts_with("control") {
                settled.unwrap();
                let reply = history.engage_reply_detail(&target, &id).await;
                assert!(matches!(reply, Ok(Some(_))), "{name}: {reply:?}");
            } else {
                assert!(
                    matches!(settled, Err(VisitError::Denied)),
                    "{name}: {settled:?}"
                );
                assert_eq!(
                    history.engage_cached_status(&target, &id),
                    Some(LocalEngageStatus::Unknown),
                    "{name}"
                );
            }
        }
    }

    /// ENG-05: the detail validates the turn body of a settled reply too, even when the
    /// receipt rows are well formed (here restored from the journal, no cache).
    #[tokio::test]
    async fn detail_validates_the_turn_artifact_of_a_settled_reply() {
        for (version, readable) in [(None, true), (Some(2), false)] {
            let (rig, target, id, _env) = attached("request").await;
            let body = turn_body(
                &target.attempt,
                &target.root,
                1,
                0,
                "private reply",
                version,
            );
            let artifact = forge_turn(&rig, &target, 1, body).await;
            let entry = reservation(&target, "instruction", LocalEngageStatus::Unknown);
            let replied = LocalEngageReceipt::Replied {
                request: "request".into(),
                ordinal: 1,
                artifact,
            };
            rig.history
                .append_engagement(&id, &entry, replied)
                .await
                .unwrap();
            let result = rig.restarted().engage_reply_detail(&target, &id).await;
            if readable {
                assert_eq!(result.unwrap().unwrap().text, "private reply");
            } else {
                assert!(matches!(result, Err(VisitError::Denied)), "{result:?}");
            }
        }
    }

    /// ENG-03: a custody withdrawal that lands after the obligation write and before the
    /// gated enqueue sends nothing and settles as the existing refusal.
    #[tokio::test]
    async fn custody_withdrawn_before_the_enqueue_sends_nothing_and_refuses() {
        let rig = rig().await;
        let history = &rig.history;
        let target = LocalEngageTarget {
            root: "root".into(),
            attempt: AgentId::new(),
        };
        history.begin(&target.root, &target.attempt).unwrap();
        let withdraw = || history.forget(&target.attempt);
        let idle = || {};
        let bus = GateBus {
            before: &withdraw,
            after: &idle,
            enqueued: AtomicUsize::new(0),
        };
        let command = engage_command(&target, "withdrawn-before");
        let status = history
            .engage_submit(
                command.clone(),
                &Registry(true),
                &bus,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let refused = LocalEngageStatus::Refused {
            reason: LocalEngageRefusal::Unavailable,
        };
        assert_eq!(status, refused);
        assert_eq!(bus.enqueued.load(Ordering::SeqCst), 0, "nothing was sent");
        let raw = tokio::fs::read_to_string(rig.journal.path()).await.unwrap();
        assert_eq!(engagement_rows(&raw, &command.correlation), 2);
        assert_eq!(
            rig.restarted()
                .engage_status(&target, &command.correlation)
                .await
                .unwrap(),
            Some(refused)
        );
    }

    /// ENG-03: custody withdrawn after the enqueue, before the handoff returns, is never
    /// reported as Accepted: the outcome is Unknown (a control handoff is Accepted).
    #[tokio::test]
    async fn custody_withdrawn_after_the_enqueue_settles_unknown_never_accepted() {
        for withdrawn in [false, true] {
            let rig = rig().await;
            let history = &rig.history;
            let target = LocalEngageTarget {
                root: "root".into(),
                attempt: AgentId::new(),
            };
            history.begin(&target.root, &target.attempt).unwrap();
            let withdraw = || history.forget(&target.attempt);
            let idle = || {};
            let bus = GateBus {
                before: &idle,
                after: if withdrawn { &withdraw } else { &idle },
                enqueued: AtomicUsize::new(0),
            };
            let command = engage_command(&target, "withdrawn-after");
            let status = history
                .engage_submit(
                    command.clone(),
                    &Registry(true),
                    &bus,
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            let (expected, rows) = if withdrawn {
                (LocalEngageStatus::Unknown, 2)
            } else {
                (LocalEngageStatus::Accepted, 1)
            };
            assert_eq!(status, expected, "withdrawn: {withdrawn}");
            assert_eq!(bus.enqueued.load(Ordering::SeqCst), 1, "sent once");
            assert_eq!(
                history.engage_cached_status(&target, &command.correlation),
                Some(expected)
            );
            let raw = tokio::fs::read_to_string(rig.journal.path()).await.unwrap();
            assert_eq!(engagement_rows(&raw, &command.correlation), rows);
        }
    }

    /// ENG-05: a durable prefix that is not a clean `Attached` for the request never gets a
    /// `Replied` row, even when the in-memory entry is forged to `Attached`: nothing is
    /// appended and the entry ends `Unknown`.
    #[tokio::test]
    async fn a_non_attached_durable_prefix_never_gets_a_replied_row() {
        for name in [
            "durable unknown",
            "durable refused",
            "attached for another request",
        ] {
            let (rig, target, id, env) = attached("request").await;
            let history = &rig.history;
            history
                .record_turn(&target.attempt, &AgentId::root(), 1, &[], "private reply")
                .await
                .unwrap();
            let entry = reservation(&target, "instruction", LocalEngageStatus::Unknown);
            let landing = match name {
                "durable unknown" => LocalEngageReceipt::Unknown,
                "durable refused" => LocalEngageReceipt::Refused {
                    reason: LocalEngageRefusal::Unavailable,
                },
                _ => LocalEngageReceipt::Attached {
                    request: "other".into(),
                },
            };
            history
                .append_engagement(&id, &entry, landing)
                .await
                .unwrap();
            // Memory still says Attached for the request being settled (forged).
            seed(
                history,
                &id,
                Reservation {
                    status: LocalEngageStatus::Attached {
                        request: "request".into(),
                    },
                    ..entry
                },
            );
            let raw = tokio::fs::read_to_string(rig.journal.path()).await.unwrap();
            let before = engagement_rows(&raw, &id);
            let settled = history
                .engage_reply(&env, "request", 1, "private reply", &Registry(true))
                .await;
            assert!(
                matches!(settled, Err(VisitError::Denied)),
                "{name}: {settled:?}"
            );
            let raw = tokio::fs::read_to_string(rig.journal.path()).await.unwrap();
            assert_eq!(
                engagement_rows(&raw, &id),
                before,
                "{name}: nothing appended"
            );
            assert!(!raw.contains("\"replied\""), "{name}: no Replied row");
            assert_eq!(
                history.engage_cached_status(&target, &id),
                Some(LocalEngageStatus::Unknown),
                "{name}"
            );
        }
    }

    /// ENG-05: the predecessor check evaluated at the append boundary accepts exactly a
    /// clean `Attached` prefix for the request plus one committed turn row citing the
    /// artifact, and nothing else.
    #[tokio::test]
    async fn the_predecessor_check_accepts_only_a_clean_attached_prefix_and_one_cited_turn() {
        let (rig, target, _id, _env) = attached("request").await;
        let body = turn_body(&target.attempt, &target.root, 1, 0, "private reply", None);
        let artifact = forge_turn(&rig, &target, 1, body).await;
        let other_body = turn_body(&target.attempt, &target.root, 2, 0, "private reply", None);
        let other = forge_turn(&rig, &target, 2, other_body).await;
        let entry = reservation(&target, "instruction", LocalEngageStatus::Unknown);
        let rows = |receipts: Vec<LocalEngageReceipt>| -> Vec<EngageRow> {
            receipts
                .into_iter()
                .map(|receipt| EngageRow {
                    root: target.root.clone(),
                    attempt: target.attempt.clone(),
                    digest: entry.digest,
                    receipt,
                })
                .collect()
        };
        let attached_to = |request: &str| LocalEngageReceipt::Attached {
            request: request.into(),
        };
        let turn = |partial: bool, artifact: &EvidenceArtifact| TurnRow {
            root: target.root.clone(),
            ordinal: 1,
            artifact: artifact.clone(),
            partial,
            stamp_ms: 1,
        };
        let settles = |rows: &[EngageRow], turns: &[TurnRow], cited: &EvidenceArtifact| {
            settles_reply(rows, turns, &entry, "request", 1, cited)
        };
        let clean = rows(vec![LocalEngageReceipt::Recorded, attached_to("request")]);
        let one = [turn(false, &artifact)];
        assert!(settles(&clean, &one, &artifact), "control");

        let terminal = rows(vec![
            LocalEngageReceipt::Recorded,
            attached_to("request"),
            LocalEngageReceipt::Unknown,
        ]);
        assert!(!settles(&terminal, &one, &artifact), "terminal prefix");
        let replied = rows(vec![
            LocalEngageReceipt::Recorded,
            attached_to("request"),
            LocalEngageReceipt::Replied {
                request: "request".into(),
                ordinal: 1,
                artifact: artifact.clone(),
            },
        ]);
        assert!(!settles(&replied, &one, &artifact), "already replied");
        let different = rows(vec![LocalEngageReceipt::Recorded, attached_to("other")]);
        assert!(!settles(&different, &one, &artifact), "another request");
        let unattached = rows(vec![LocalEngageReceipt::Recorded]);
        assert!(!settles(&unattached, &one, &artifact), "not attached");
        assert!(!settles(&clean, &[], &artifact), "no turn row");
        let twice = [turn(false, &artifact), turn(false, &artifact)];
        assert!(!settles(&clean, &twice, &artifact), "two turn rows");
        assert!(
            !settles(&clean, &[turn(true, &artifact)], &artifact),
            "partial"
        );
        assert!(!settles(&clean, &one, &other), "another artifact");
    }

    /// A registry whose terminal accounting already settled the obligation: the reply's
    /// commit is never run.
    struct LostRace;

    #[async_trait::async_trait]
    impl EngageRegistry for LostRace {
        async fn engage_target_available(&self, _attempt: &AgentId) -> bool {
            true
        }

        async fn engage_settle_reply<'a>(
            &self,
            _attempt: &AgentId,
            _correlation: &CorrelationId,
            commit: futures::future::BoxFuture<'a, Result<(), VisitError>>,
        ) -> Result<(), VisitError> {
            drop(commit);
            Err(VisitError::Denied)
        }
    }

    /// An attached request with one committed private turn, ready to be settled.
    async fn attached_with_turn(
        rig: &Rig,
        id: &CorrelationId,
    ) -> (LocalEngageTarget, AgentDelivery) {
        let history = &rig.history;
        let target = LocalEngageTarget {
            root: "root-a".into(),
            attempt: AgentId::new(),
        };
        history.begin(&target.root, &target.attempt).unwrap();
        accepted(history, &target, id, "instruction").await;
        let env = delivery(&target, id, "instruction", DeliveryDisposition::MustReport);
        history.engage_attach(&env, "request".into()).await.unwrap();
        history
            .record_turn(&target.attempt, &AgentId::root(), 1, &[], "private reply")
            .await
            .unwrap();
        (target, env)
    }

    /// R2: the `Replied` row and the obligation's discharge are ONE journal line (same
    /// sequence number), so a kill can never separate them; and when terminal accounting
    /// won, nothing is written and no `Replied` is published.
    #[tokio::test]
    async fn a_reply_commits_with_its_discharge_and_a_lost_race_publishes_nothing() {
        let rig = rig().await;
        let id = CorrelationId::new("settle-id");
        let (target, env) = attached_with_turn(&rig, &id).await;
        rig.history
            .engage_reply(&env, "request", 1, "private reply", &Registry(true))
            .await
            .unwrap();
        let entries = rig.journal.load().await.unwrap();
        let replied_seq = entries
            .iter()
            .find_map(|entry| match &entry.record {
                JournalRecord::Room(RoomEvent::LocalEngagement {
                    receipt: LocalEngageReceipt::Replied { .. },
                    ..
                }) => Some(entry.seq),
                _ => None,
            })
            .expect("a Replied row");
        let discharged = JournalRecord::ObligationDischarged {
            node: target.attempt.clone(),
            correlation_id: id.clone(),
        };
        assert!(
            entries
                .iter()
                .any(|entry| entry.seq == replied_seq && entry.record == discharged),
            "the discharge shares the reply's journal line"
        );

        let lost = CorrelationId::new("lost-race");
        let (lost_target, lost_env) = attached_with_turn(&rig, &lost).await;
        let before = tokio::fs::read_to_string(rig.journal.path()).await.unwrap();
        let settled = rig
            .history
            .engage_reply(&lost_env, "request", 1, "private reply", &LostRace)
            .await;
        assert!(matches!(settled, Err(VisitError::Denied)), "{settled:?}");
        assert_eq!(
            tokio::fs::read_to_string(rig.journal.path()).await.unwrap(),
            before,
            "nothing is written when terminal accounting won"
        );
        assert_eq!(
            rig.history.engage_cached_status(&lost_target, &lost),
            Some(LocalEngageStatus::Unknown),
            "no Replied is published"
        );
    }

    /// A delivery that crossed the operator handoff never prints the instruction when it
    /// (or its envelope or body) is formatted.
    #[tokio::test]
    async fn the_operator_delivery_never_debug_prints_its_instruction() {
        struct CaptureBus(std::sync::Mutex<Option<Envelope<AgentMessage>>>); // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: test double, short critical section, never held across .await (process-architecture 1.2)

        #[async_trait::async_trait]
        impl AgentMessageBus for CaptureBus {
            async fn deliver(
                &self,
                _to: &AgentId,
                _env: Envelope<AgentMessage>,
            ) -> Result<crate::domain::models::DeliveryOutcome, crate::domain::ports::DeliveryError>
            {
                panic!("an engagement never uses the ordinary relay");
            }

            async fn deliver_operator_instruction(
                &self,
                _to: &AgentId,
                env: Envelope<AgentMessage>,
                _writer: &CancellationToken,
                custody: &(dyn for<'a> Fn(&'a mut (dyn FnMut() + 'a)) -> bool + Send + Sync),
            ) -> Result<crate::domain::models::DeliveryOutcome, crate::domain::ports::DeliveryError>
            {
                custody(&mut || {
                    *self.0.lock().unwrap() = Some(env.clone());
                });
                Ok(crate::domain::models::DeliveryOutcome::Accepted)
            }
        }

        const SECRET: &str = "sk-live-pasted-credential";
        let rig = rig().await;
        let target = LocalEngageTarget {
            root: "root".into(),
            attempt: AgentId::new(),
        };
        rig.history.begin(&target.root, &target.attempt).unwrap();
        let bus = CaptureBus(Default::default());
        let command = LocalEngageCommand {
            text: SECRET.into(),
            ..engage_command(&target, "debug-print")
        };
        let status = rig
            .history
            .engage_submit(
                command.clone(),
                &Registry(true),
                &bus,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(status, LocalEngageStatus::Accepted);
        let envelope = bus
            .0
            .lock()
            .unwrap()
            .take()
            .expect("the handed-off envelope");
        assert_eq!(envelope.body.content, SECRET, "the real bytes are sent");
        let delivery = AgentDelivery::new(
            envelope.clone(),
            DeliveryMode::Aside,
            DeliveryDisposition::MustReport,
        );
        for shown in [
            format!("{command:?}"),
            format!("{:?}", envelope.body),
            format!("{envelope:?}"),
            format!("{delivery:?}"),
            format!("{delivery:#?}"),
        ] {
            assert!(!shown.contains(SECRET), "printed the instruction: {shown}");
        }
    }

    /// R2: a journal that moves while the reply is read is reported as `Changed`, never as
    /// a denial, and nothing read is returned. The projection is held at the journal's
    /// file lock, so the move deterministically falls inside the read.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_journal_that_moves_during_the_reply_read_is_reported_as_changed() {
        use std::io::Write;
        use std::os::unix::io::AsRawFd;

        let rig = rig().await;
        let id = CorrelationId::new("moving");
        let (target, env) = attached_with_turn(&rig, &id).await;
        rig.history
            .engage_reply(&env, "request", 1, "private reply", &Registry(true))
            .await
            .unwrap();
        let next = rig.journal.load().await.unwrap().last().unwrap().seq + 1;
        let mut line = serde_json::to_vec(&crate::domain::models::JournalEntry::new(
            next,
            JournalRecord::Room(RoomEvent::LocalEngagement {
                root: "other".into(),
                attempt: AgentId::new(),
                correlation: CorrelationId::new("unrelated"),
                digest: hash_body("unrelated"),
                receipt: LocalEngageReceipt::Recorded,
            }),
            // Never earlier than the journal's own last stamp.
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64
                + 60_000,
        ))
        .unwrap();
        line.push(b'\n');

        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(rig.journal.path().with_extension("lock"))
            .unwrap();
        // SAFETY: the descriptor is valid for the lifetime of `lock`.
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
        let mut read = Box::pin(rig.history.engage_reply_detail(&target, &id));
        // The first poll opens the journal (recording its revision) and starts the
        // projection, which then waits for the lock.
        assert!(futures::poll!(read.as_mut()).is_pending());
        std::fs::OpenOptions::new()
            .append(true)
            .open(rig.journal.path())
            .unwrap()
            .write_all(&line)
            .unwrap();
        drop(lock);
        let result = read.await;
        assert!(matches!(result, Err(VisitError::Changed)), "{result:?}");
        // The next read starts from the new revision and verifies.
        let reread = rig.history.engage_reply_detail(&target, &id).await;
        assert_eq!(reread.unwrap().unwrap().text, "private reply");
    }
}
