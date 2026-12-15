//! Row `engage-landing` (AC3): Engage reads go through the bounded Visit projection and never
//! through the unbounded `NodeJournal::load()`.
//!
//! `NodeJournal::load_count()` is a process-wide static, so this root keeps its own binary:
//! an exact count is only sound with the process to itself.
#![cfg(all(feature = "local-engage", feature = "test-instrumentation"))]

use std::sync::Arc;

use rustain::adapters::artifact::FileSystemArtifactStore;
use rustain::domain::models::orchestration_room::{HostBinding, LocalEngageReceipt};
use rustain::domain::models::{
    AgentId, AgentMetrics, CapabilityTokenId, CorrelationId, JournalEntry, JournalRecord,
    NodeState, Op, RoomEvent,
};
use rustain::domain::ports::RelationshipDeliveryPolicy;
use rustain::infrastructure::subagent::session_history::{SessionHistory, VisitError, hash_body};
use rustain::infrastructure::subagent::{
    AgentHandle, ENGAGE_SETTLE_HEADROOM, LocalEngageCommand, LocalEngageStatus, LocalEngageTarget,
    LocalMessageBus, MailboxBudget, NodeJournal, NodeTree,
};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn engage_lookups_and_submits_never_call_the_unbounded_journal_load() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Arc::new(NodeJournal::open_workspace(dir.path()).await.unwrap());
    let store = Arc::new(FileSystemArtifactStore::new(dir.path()));
    let history = SessionHistory::new(
        journal.clone(),
        store,
        HostBinding::new("host", "workspace"),
    );
    let target = LocalEngageTarget {
        root: "root".into(),
        attempt: AgentId::new(),
    };
    history.begin(&target.root, &target.attempt).unwrap();
    let tree = NodeTree::new();
    let bus = LocalMessageBus::new(tree.clone(), Arc::new(RelationshipDeliveryPolicy));
    let writer = CancellationToken::new();

    NodeJournal::reset_load_count();
    // A fresh correlation is looked up durably before anything else. The attempt has no
    // live node, so the submit is denied after that lookup and appends nothing.
    let command = LocalEngageCommand {
        target: target.clone(),
        correlation: CorrelationId::new("fresh-submit"),
        text: "private instruction".into(),
    };
    let submitted = history.engage_submit(command, &tree, &bus, &writer).await;
    assert!(
        matches!(submitted, Err(VisitError::Denied)),
        "{submitted:?}"
    );
    assert_eq!(
        history
            .engage_status(&target, &CorrelationId::new("fresh-status"))
            .await
            .unwrap(),
        None
    );
    assert!(
        history
            .engage_reply_detail(&target, &CorrelationId::new("fresh-reply"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        NodeJournal::load_count(),
        0,
        "no Engage path may call the unbounded NodeJournal::load()"
    );

    // Positive control: the instrumentation observes an actual load.
    let _ = journal.load().await.unwrap();
    assert_eq!(NodeJournal::load_count(), 1);
}

// The tests below share this binary with the exact-count test above, so they never call
// `NodeJournal::load()`: they read the journal file themselves, which also proves every
// line of it parses.

/// The Visit scan budget (`MAX_VISIT_JOURNAL_BYTES`), a private constant of the journal.
const SCAN_BUDGET: usize = 64 * 1024 * 1024;
/// A 13-digit stamp, as every real append writes.
const STAMP_MS: i64 = 1_700_000_000_000;

struct Live {
    _dir: tempfile::TempDir,
    journal: Arc<NodeJournal>,
    history: SessionHistory,
    tree: NodeTree,
    bus: LocalMessageBus,
    target: LocalEngageTarget,
    commands: tokio::sync::mpsc::Receiver<Op>,
    writer: CancellationToken,
}

/// A real running, owned node registered in a journaled tree, with its live Visit scope.
async fn live() -> Live {
    let dir = tempfile::tempdir().unwrap();
    let journal = Arc::new(NodeJournal::open_workspace(dir.path()).await.unwrap());
    let history = SessionHistory::new(
        journal.clone(),
        Arc::new(FileSystemArtifactStore::new(dir.path())),
        HostBinding::new("host", "workspace"),
    );
    let attempt = AgentId::new();
    let target = LocalEngageTarget {
        root: "root".into(),
        attempt: attempt.clone(),
    };
    history.begin(&target.root, &attempt).unwrap();
    let tree = NodeTree::new().with_journal(journal.clone());
    let (command_tx, commands) = tokio::sync::mpsc::channel(8);
    let (status, _status_rx) = tokio::sync::watch::channel(NodeState::Created);
    let (_metrics_tx, metrics) = tokio::sync::watch::channel(AgentMetrics::default());
    let handle = AgentHandle {
        isolated: false,
        agent_id: attempt.clone(),
        token: CapabilityTokenId::root(),
        command_tx,
        cancel_token: CancellationToken::new(),
        depth: 1,
        subagent_type: "test".into(),
        spawned_at: STAMP_MS,
        status,
        metrics,
        mailbox_budget: MailboxBudget::new(),
    };
    tree.register(attempt.clone(), AgentId::root(), handle)
        .await
        .unwrap();
    tree.try_set_state(&attempt, NodeState::Running)
        .await
        .unwrap();
    let bus = LocalMessageBus::new(tree.clone(), Arc::new(RelationshipDeliveryPolicy));
    Live {
        _dir: dir,
        journal,
        history,
        tree,
        bus,
        target,
        commands,
        writer: CancellationToken::new(),
    }
}

/// Every line of the journal, parsed; the sequence must be contiguous.
fn journal_rows(live: &Live) -> Vec<JournalEntry> {
    let rows: Vec<JournalEntry> = std::fs::read_to_string(live.journal.path())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.seq, index as u64 + 1, "contiguous sequence");
    }
    rows
}

fn file_len(live: &Live) -> usize {
    std::fs::metadata(live.journal.path()).unwrap().len() as usize
}

fn encoded_len(seq: u64, record: JournalRecord) -> usize {
    serde_json::to_vec(&JournalEntry::new(seq, record, STAMP_MS))
        .unwrap()
        .len()
        + 1
}

fn recorded_receipt(live: &Live, correlation: &str, text: &str) -> JournalRecord {
    JournalRecord::Room(RoomEvent::LocalEngagement {
        root: live.target.root.clone(),
        attempt: live.target.attempt.clone(),
        correlation: CorrelationId::new(correlation),
        digest: hash_body(text),
        receipt: LocalEngageReceipt::Recorded,
    })
}

/// Append one valid, padded `Successor` row so that the `Recorded` receipt `engage_submit`
/// writes next leaves the file exactly `end` bytes long.
async fn pad_before_receipt(live: &Live, correlation: &str, text: &str, end: usize) {
    let rows = journal_rows(live);
    let seq = rows.last().map_or(1, |row| row.seq + 1);
    let (predecessor, successor_id) = (AgentId::new(), AgentId::new());
    let successor = |alias: String| JournalRecord::Successor {
        predecessor: predecessor.clone(),
        successor: successor_id.clone(),
        alias,
    };
    let bare = encoded_len(seq, successor(String::new()));
    let receipt = encoded_len(seq + 1, recorded_receipt(live, correlation, text));
    let alias = end - receipt - file_len(live) - bare;
    live.journal
        .append(successor("a".repeat(alias)))
        .await
        .unwrap();
}

fn command(live: &Live, correlation: &str, text: &str) -> LocalEngageCommand {
    LocalEngageCommand {
        target: live.target.clone(),
        correlation: CorrelationId::new(correlation),
        text: text.into(),
    }
}

fn count(rows: &[JournalEntry], wanted: impl Fn(&JournalRecord) -> bool) -> usize {
    rows.iter().filter(|row| wanted(&row.record)).count()
}

/// A real submit whose `Recorded` receipt ends the journal exactly at the per-engagement
/// headroom: the receipt and the obligation row (admitted with its small allowance above
/// that point) are both appended through the bounded projection over valid rows, and the
/// handoff is Accepted and queued.
#[tokio::test]
async fn engage_submit_exactly_at_the_settle_headroom_is_accepted_over_valid_rows() {
    let mut live = live().await;
    let text = "private instruction";
    let end = SCAN_BUDGET - ENGAGE_SETTLE_HEADROOM;
    pad_before_receipt(&live, "near-cap-ok", text, end).await;
    let status = live
        .history
        .engage_submit(
            command(&live, "near-cap-ok", text),
            &live.tree,
            &live.bus,
            &live.writer,
        )
        .await
        .unwrap();
    assert_eq!(status, LocalEngageStatus::Accepted);
    assert!(matches!(live.commands.try_recv(), Ok(Op::Deliver(_))));
    let rows = journal_rows(&live);
    assert!(file_len(&live) < SCAN_BUDGET);
    assert_eq!(
        count(&rows, |record| matches!(
            record,
            JournalRecord::ObligationAccepted { .. }
        )),
        1
    );
    assert_eq!(
        count(&rows, |record| matches!(
            record,
            JournalRecord::Room(RoomEvent::LocalEngagement { .. })
        )),
        1,
        "only the Recorded receipt"
    );
}

/// One byte past the headroom the `Recorded` receipt itself is refused: nothing is written,
/// nothing is queued, no slot is reserved, no obligation exists, the journal is still valid
/// and below the budget, and the ledger holds no entry for the correlation.
#[tokio::test]
async fn engage_submit_one_byte_past_the_settle_headroom_is_refused_before_any_write() {
    let mut live = live().await;
    let text = "private instruction";
    let end = SCAN_BUDGET - ENGAGE_SETTLE_HEADROOM + 1;
    pad_before_receipt(&live, "near-cap-full", text, end).await;
    let before = file_len(&live);
    let result = live
        .history
        .engage_submit(
            command(&live, "near-cap-full", text),
            &live.tree,
            &live.bus,
            &live.writer,
        )
        .await;
    assert!(matches!(result, Err(VisitError::Storage(_))), "{result:?}");
    assert_eq!(file_len(&live), before, "nothing was appended");
    assert!(matches!(
        live.commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    let budget = live
        .tree
        .delivery_target(&live.target.attempt)
        .await
        .unwrap()
        .mailbox_budget;
    assert_eq!((budget.reserved_total(), budget.current()), (0, 0));
    let rows = journal_rows(&live);
    assert_eq!(
        count(&rows, |record| matches!(
            record,
            JournalRecord::ObligationAccepted { .. } | JournalRecord::ObligationDischarged { .. }
        )),
        0,
        "no obligation row was written"
    );
    assert_eq!(
        count(&rows, |record| matches!(
            record,
            JournalRecord::Room(RoomEvent::LocalEngagement { .. })
        )),
        0,
        "no receipt was written"
    );
    assert_eq!(
        live.history
            .engage_cached_status(&live.target, &CorrelationId::new("near-cap-full")),
        None
    );
}
