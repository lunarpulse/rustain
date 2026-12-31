//! Standing grants and who they answer: the operator's turns, never unattended work.

use std::sync::{Arc, Mutex};

use super::{ApprovalRuntime, ApprovalSource};

use crate::domain::errors::ApprovalPersistenceError;
use crate::domain::models::conversation_delivery::LocalPrincipal;
use crate::domain::models::{
    ApprovalOutcome, ApprovalScope, AutoApprovePolicy, PermissionResolution, ToolRisk,
};
use crate::domain::ports::ApprovalPersistencePort;
use crate::domain::services::approval_runtime::SessionApprovalSet;

#[derive(Default)]
struct Saves(Mutex<Vec<ApprovalScope>>);

#[async_trait::async_trait]
impl ApprovalPersistencePort for Saves {
    async fn load(&self) -> Result<SessionApprovalSet, ApprovalPersistenceError> {
        Ok(SessionApprovalSet::default())
    }
    async fn save(&self, scope: ApprovalScope) -> Result<(), ApprovalPersistenceError> {
        self.0.lock().unwrap().push(scope);
        Ok(())
    }
}

fn runtime(policy: AutoApprovePolicy, loaded: bool) -> (Arc<ApprovalRuntime>, Arc<Saves>) {
    runtime_for(policy, loaded, true)
}

fn runtime_for(
    policy: AutoApprovePolicy,
    loaded: bool,
    children_ride_grants: bool,
) -> (Arc<ApprovalRuntime>, Arc<Saves>) {
    let mut grants = SessionApprovalSet::default();
    if loaded {
        grants.always_tools.insert("Bash".into());
    }
    let saves = Arc::new(Saves::default());
    let runtime = ApprovalRuntime::with_standing_grants(
        16,
        saves.clone(),
        policy,
        grants,
        children_ride_grants,
    );
    (runtime, saves)
}

fn operator_turn() -> ApprovalSource {
    ApprovalSource::ForegroundTurn {
        conversation_id: "c".into(),
    }
}

fn child(id: &str) -> ApprovalSource {
    ApprovalSource::ForegroundSubagent {
        conversation_id: id.into(),
        parent_tool_call_id: "t".into(),
        subagent_type: "general".into(),
    }
}

/// Whether a Bash call of `source` waits for a card.
async fn waits(
    runtime: &ApprovalRuntime,
    source: ApprovalSource,
    tainted: bool,
    unattended: bool,
) -> bool {
    let (id, _rx) = runtime
        .request_barred(
            source,
            "Bash".into(),
            serde_json::json!({"command": "ls"}),
            ToolRisk::Elevated,
            None,
            None,
            tainted,
            unattended,
        )
        .await;
    id.is_some()
}

#[tokio::test]
async fn a_loaded_grant_answers_the_operators_turn_and_never_unattended_work() {
    let (runtime, _) = runtime(AutoApprovePolicy::Ask, true);
    assert!(!waits(&runtime, operator_turn(), false, false).await);
    // A cron or channel turn is known by its route.
    assert!(waits(&runtime, operator_turn(), false, true).await);
    // Where children ride the grants (the terminal) a child is answered.
    assert!(!waits(&runtime, child("kid"), false, false).await);
}

#[tokio::test]
async fn a_host_that_keeps_children_from_grants_gives_every_child_a_card() {
    for source in [
        child("kid"),
        ApprovalSource::BackgroundAgent {
            conversation_id: "bg".into(),
            task_id: "t".into(),
            subagent_type: "general".into(),
        },
    ] {
        let (runtime, saves) = runtime_for(AutoApprovePolicy::Ask, true, false);
        assert!(waits(&runtime, source.clone(), false, false).await);
        // The operator's own turn is still answered, and `a` on the child's card is `Once`.
        assert!(!waits(&runtime, operator_turn(), false, false).await);
        let (id, rx) = runtime
            .request(
                source,
                "Write".into(),
                serde_json::json!({"file_path": "a"}),
                ToolRisk::Standard,
                None,
                None,
            )
            .await;
        runtime
            .resolve(
                &id.expect("a card"),
                ApprovalOutcome::AlwaysAndSave {
                    scope: ApprovalScope::Tool("Write".into()),
                },
                PermissionResolution::Operator,
            )
            .await;
        assert!(matches!(
            rx.await.expect("resolved").outcome,
            ApprovalOutcome::Once
        ));
        assert!(saves.0.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_loaded_grant_still_leaves_another_partys_and_tainted_turns_a_card() {
    let (runtime, _) = runtime(AutoApprovePolicy::Ask, true);
    let session = ApprovalSource::LocalSession {
        conversation_id: "c".into(),
        principal: LocalPrincipal::parse("session-aa").unwrap(),
    };
    assert!(waits(&runtime, session, false, false).await);
    assert!(waits(&runtime, operator_turn(), true, false).await);
}

#[tokio::test]
async fn an_always_on_an_unattended_card_counts_as_once_and_saves_nothing() {
    let (runtime, saves) = runtime(AutoApprovePolicy::Ask, false);
    let (unattended, rx) = runtime
        .request_barred(
            operator_turn(),
            "Bash".into(),
            serde_json::json!({"command": "ls"}),
            ToolRisk::Elevated,
            None,
            None,
            false,
            true,
        )
        .await;
    let (pending_other, _rx_other) = runtime
        .request_barred(
            ApprovalSource::ForegroundTurn {
                conversation_id: "later".into(),
            },
            "Bash".into(),
            serde_json::json!({"command": "ls"}),
            ToolRisk::Elevated,
            None,
            None,
            false,
            true,
        )
        .await;
    assert!(
        runtime
            .resolve(
                &unattended.expect("a card"),
                ApprovalOutcome::AlwaysAndSave {
                    scope: ApprovalScope::Tool("Bash".into()),
                },
                PermissionResolution::Operator,
            )
            .await
    );
    assert!(matches!(
        rx.await.expect("resolved").outcome,
        ApprovalOutcome::Once
    ));
    assert!(saves.0.lock().unwrap().is_empty(), "nothing is saved");
    assert!(runtime.snapshot_session().await.always_tools.is_empty());
    // The grant it did not give covers neither a pending unattended card nor the operator.
    assert!(
        runtime
            .pending_review(
                &pending_other.expect("still waiting"),
                crate::domain::services::approval_runtime::ReviewScope::AllTools
            )
            .await
            .is_some()
    );
    assert!(waits(&runtime, operator_turn(), false, false).await);
}

#[tokio::test]
async fn an_always_on_an_operator_card_does_not_sweep_a_pending_unattended_card() {
    let (runtime, saves) = runtime(AutoApprovePolicy::Ask, false);
    let (operator, _rx) = runtime
        .request_barred(
            operator_turn(),
            "Bash".into(),
            serde_json::json!({"command": "ls"}),
            ToolRisk::Elevated,
            None,
            None,
            false,
            false,
        )
        .await;
    let (cron, _rx_cron) = runtime
        .request_barred(
            ApprovalSource::ForegroundTurn {
                conversation_id: "cron".into(),
            },
            "Bash".into(),
            serde_json::json!({"command": "ls"}),
            ToolRisk::Elevated,
            None,
            None,
            false,
            true,
        )
        .await;
    runtime
        .resolve(
            &operator.expect("a card"),
            ApprovalOutcome::AlwaysAndSave {
                scope: ApprovalScope::Tool("Bash".into()),
            },
            PermissionResolution::Operator,
        )
        .await;
    assert_eq!(saves.0.lock().unwrap().len(), 1);
    assert!(
        runtime
            .pending_review(
                &cron.expect("a card"),
                crate::domain::services::approval_runtime::ReviewScope::AllTools
            )
            .await
            .is_some(),
        "the unattended card was not answered by the grant"
    );
}

#[tokio::test]
async fn a_host_that_keeps_children_from_grants_keeps_the_subagent_policy() {
    let (runtime, _) = runtime_for(AutoApprovePolicy::Allow, false, false);
    assert!(
        !waits(&runtime, child("kid"), false, false).await,
        "auto_approve = allow still answers a child"
    );
}

// ── Story 26.11 (F26.11-01): a decision is bound to the writer lease that made it ──

#[tokio::test]
async fn a_decision_under_a_lease_that_moved_on_consumes_nothing_and_a_live_one_does() {
    let (rt, _saves) = runtime(AutoApprovePolicy::Ask, false);
    let (id, rx) = rt
        .request(
            ApprovalSource::ForegroundSubagent {
                conversation_id: "child".into(),
                parent_tool_call_id: "t".into(),
                subagent_type: "in-process".into(),
            },
            "Write".into(),
            serde_json::json!({"file_path": "a"}),
            ToolRisk::Standard,
            None,
            None,
        )
        .await;
    let id = id.expect("a card");
    let dead = |_lease: u64| false;
    assert!(
        !rt.resolve_leased(
            &id,
            ApprovalOutcome::Once,
            PermissionResolution::Operator,
            7,
            &dead
        )
        .await,
        "a departed writer's decision was consumed"
    );
    assert!(
        rt.pending_review(
            &id,
            crate::domain::services::approval_runtime::ReviewScope::AllTools
        )
        .await
        .is_some(),
        "the card did not stay pending for the writer who holds the lease now"
    );
    let live = |lease: u64| lease == 9;
    assert!(
        rt.resolve_leased(
            &id,
            ApprovalOutcome::Once,
            PermissionResolution::Operator,
            9,
            &live
        )
        .await
    );
    assert_eq!(rt.take_decision_lease(&id).await, Some(9));
    assert!(rx.await.is_ok());
}
