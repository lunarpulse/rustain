//! Bounded task observation beside the first-answer receipt (Story 26.6,
//! slice 2; ADR-26-6-01 decision 4).
//!
//! The operator rail's receipt is decided by the first answer alone. When an
//! opted-in peer answered an item-less send with a task that is still going
//! (`submitted` or `working`), the sender may also *watch* that task: poll
//! `GetTask` on the task id the peer returned and tell the operator each state
//! it really reported. Nothing here changes, delays or revises the receipt, and
//! nothing here sends work, cancels, or answers a question: it only reads.
//!
//! A poll that loses the peer, the deadline, or an illegal state sequence ends
//! the observation as **unknown**: never completed, never not-sent.

use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;

use super::driver::{TaskClient, disclosable_task_id};
use super::error::A2aError;
use super::jsonrpc::CODE_TASK_NOT_FOUND;
use super::lifecycle::{A2aTaskTransport, TaskSnapshot};
use super::task::A2aTaskState;
use crate::domain::events::AppEvent;
use crate::domain::models::NoticeLevel;

/// How often, for how long and at most how many times one task is polled.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ObservePolicy {
    pub interval: Duration,
    pub deadline: Duration,
    pub max_polls: usize,
}

impl Default for ObservePolicy {
    fn default() -> Self {
        // A unit test drives real loopback peers; its bound is short so a
        // lost-peer case ends in tens of milliseconds, not minutes.
        if cfg!(test) {
            Self {
                interval: Duration::from_millis(10),
                deadline: Duration::from_secs(10),
                max_polls: 300,
            }
        } else {
            Self {
                interval: Duration::from_millis(500),
                deadline: Duration::from_secs(120),
                max_polls: 300,
            }
        }
    }
}

/// The first snapshot of `answer` when it is a task worth watching: a task
/// (never a message, which is an immediate answer with no task to poll) that is
/// `submitted` or `working`. Terminal and interrupted tasks are not polled.
pub(crate) fn watchable(answer: &serde_json::Value) -> Option<TaskSnapshot> {
    answer.pointer("/status/state")?;
    let snapshot = TaskSnapshot::from_result(answer.clone()).ok()?;
    matches!(
        snapshot.state,
        A2aTaskState::Submitted | A2aTaskState::Working
    )
    .then_some(snapshot)
}

fn tell(notices: &UnboundedSender<AppEvent>, level: NoticeLevel, message: String) -> bool {
    notices
        .send(AppEvent::SystemNotice {
            // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 26.6 AC3 — the delegation runtime holds an event_tx (as its other operator notices), not an EventBus
            conversation_id: None,
            level,
            message,
        })
        .is_ok()
}

/// The state comes first: the operator's toast is cut at its width, and the long
/// task id must be the part that is cut.
fn line(alias: &str, task: &str, what: &str) -> String {
    format!(
        "· A2A task on `{alias}`: {what} (task {})",
        disclosable_task_id(task)
    )
}

/// Watch `first` until a terminal or interrupted state, the bound, or a loss.
/// Every message names only a state from the closed vocabulary and the bounded
/// task id: ⛔ no peer-authored text is shown.
pub(crate) async fn observe(
    transport: TaskClient,
    first: TaskSnapshot,
    alias: String,
    notices: UnboundedSender<AppEvent>,
    policy: ObservePolicy,
) {
    let id = first.id.clone();
    let mut shown = first.state;
    let mut current = first.state.to_rap();
    if !tell(
        &notices,
        NoticeLevel::Info,
        line(&alias, &id, shown.as_wire()),
    ) {
        return;
    }
    // One absolute deadline bounds the sleep and the get in flight alike: a
    // poll started just before expiry cannot outlive the observation or report
    // a state after it.
    let deadline = tokio::time::Instant::now() + policy.deadline;
    for _ in 0..policy.max_polls {
        if tokio::time::timeout_at(deadline, tokio::time::sleep(policy.interval))
            .await
            .is_err()
        {
            break;
        }
        let Ok(polled) = tokio::time::timeout_at(deadline, transport.tasks_get(&id)).await else {
            break;
        };
        let snapshot = match polled {
            Ok(result) => match TaskSnapshot::from_result(result) {
                Ok(snapshot) if snapshot.id == id => snapshot,
                _ => {
                    unknown(
                        &notices,
                        &alias,
                        &id,
                        "it answered with a different or unreadable task",
                    );
                    return;
                }
            },
            Err(A2aError::JsonRpc { code, .. }) if code == CODE_TASK_NOT_FOUND => {
                tell(
                    &notices,
                    NoticeLevel::Warning,
                    line(
                        &alias,
                        &id,
                        "outcome unknown, the peer no longer knows this task",
                    ),
                );
                return;
            }
            Err(_) => {
                unknown(&notices, &alias, &id, "the peer stopped answering");
                return;
            }
        };
        // `unknown` holds the current state and keeps polling.
        let Some(next) = snapshot.state.to_rap() else {
            continue;
        };
        if current != Some(next) {
            if let Some(mut previous) = current
                && previous.transition_or_err(next).is_err()
            {
                unknown(
                    &notices,
                    &alias,
                    &id,
                    "the peer reported an illegal state sequence",
                );
                return;
            }
            current = Some(next);
            shown = snapshot.state;
            if !tell(
                &notices,
                NoticeLevel::Info,
                line(&alias, &id, shown.as_wire()),
            ) {
                return;
            }
        }
        if next.is_terminal()
            || matches!(
                next,
                crate::domain::models::RapTaskState::InputRequired
                    | crate::domain::models::RapTaskState::AuthRequired
            )
        {
            return;
        }
    }
    unknown(&notices, &alias, &id, "watching stopped at its bound");
}

fn unknown(notices: &UnboundedSender<AppEvent>, alias: &str, task: &str, why: &str) {
    tell(
        notices,
        NoticeLevel::Warning,
        line(alias, task, &format!("outcome unknown, {why}")),
    );
}
