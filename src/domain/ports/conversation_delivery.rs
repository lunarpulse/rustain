//! Ports of the paired conversation (Story 26.3, ADR-26-3-01 §§2, 7).
//!
//! Four separate capabilities, never one trait, so possessing one grants none
//! of the others: submit and watch (sender / observer), receiver-only admission
//! settlement, writer-only decisions on held items, and the private sender
//! attempt store. FR200 guest dialogs live on a different port entirely.

use async_trait::async_trait;
use thiserror::Error;

use crate::domain::models::conversation_delivery::{
    AttemptId, AttemptRecord, ConversationItem, Cursor, DecisionError, DecisionOutcome,
    DeliveryReceipt, HeldDecision, ItemKey, NotSentReason, ReadHandle, SendHandle, WatchResult,
    WriterLease,
};

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum SubmitError {
    #[error("not sent: {0:?}")]
    NotSent(NotSentReason),
}

/// Sender and observer side. `submit` returns the attempt, never success: the
/// outcome arrives as receipts on `watch`.
#[async_trait]
pub trait ConversationDelivery: Send + Sync {
    async fn submit(
        &self,
        handle: &SendHandle,
        item: ConversationItem,
    ) -> Result<AttemptId, SubmitError>;

    /// Follow an authorized session or thread. An expired cursor, a restart or
    /// no cursor yields `Reset`; a foreign scope is refused without history.
    async fn watch(&self, handle: &ReadHandle, cursor: Option<&Cursor>) -> WatchResult;
}

/// Receiver-only: the scheduler and provider adapter settle what actually
/// happened to an item that left the mailbox.
#[async_trait]
pub trait ConversationAdmission: Send + Sync {
    async fn settle(&self, key: &ItemKey, receipt: DeliveryReceipt) -> Result<(), DecisionError>;
}

/// Writer-only: release or discard one held item at its expected generation.
#[async_trait]
pub trait HeldItemDecisions: Send + Sync {
    async fn decide_held(
        &self,
        item: &ItemKey,
        expected_generation: u64,
        decision: HeldDecision,
        lease: &WriterLease,
    ) -> Result<DecisionOutcome, DecisionError>;
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum AttemptStoreError {
    #[error("the attempt store cannot be read")]
    Unreadable,
    #[error("the attempt store cannot be written")]
    Unwritable,
    #[error("the attempt store holds only live uncertainties")]
    Full,
    #[error("unknown attempt")]
    Unknown,
    #[error("receipt does not follow the attempt's state")]
    Regression,
    #[error("another process owns the attempt store")]
    Busy,
}

impl AttemptStoreError {
    /// The receipt reason when this failure happens before the first write.
    #[must_use]
    pub fn not_sent(&self) -> NotSentReason {
        match self {
            Self::Full => NotSentReason::StoreFull,
            _ => NotSentReason::StoreUnavailable,
        }
    }
}

/// How an attempt record changes after it exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttemptUpdate {
    Receipt(DeliveryReceipt),
    Late(DeliveryReceipt),
    /// Authenticated evidence, classified against the record's *current* state
    /// under the store's own serialization (advance before `unknown`, late after).
    /// A repeat or weaker milestone is refused with `Regression`, unchanged.
    Evidence(DeliveryReceipt),
}

/// The private, body-free sender record. `begin` must be durable before the
/// first possible content write; a failure refuses the send locally.
pub trait AttemptStore: Send + Sync {
    fn begin(&self, record: &AttemptRecord, now_unix_ms: u64) -> Result<(), AttemptStoreError>;

    /// Persist a monotone change before it is presented as a recovered fact.
    fn update(
        &self,
        id: &AttemptId,
        update: AttemptUpdate,
    ) -> Result<AttemptRecord, AttemptStoreError>;

    fn get(&self, id: &AttemptId) -> Option<AttemptRecord>;

    /// Every retained record, unresolved ones already turned `Unknown`.
    fn records(&self) -> Vec<AttemptRecord>;
}
