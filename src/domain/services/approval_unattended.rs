//! Unattended work and standing grants.
//!
//! A standing grant (a loaded or seeded `always_*` entry, or one given with `a` on a card) is
//! the operator's answer for the turns the operator started. A cron or channel turn, and every
//! child or background agent such a turn starts, is never answered by one: it keeps the
//! unattended policy, and an `Always*` given on its card counts as `Once`.
//!
//! A cron or channel turn is known by its route. A child is known by its agent id, which the
//! runner marks here when it launches the child, so a grandchild launched from it is unattended
//! too.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use super::ApprovalRuntime;
use crate::domain::models::tool_call::ApprovalSource;

/// Ids of the child agents that run unattended work.
#[derive(Default)]
pub(super) struct UnattendedAgents(Mutex<HashSet<String>>);

/// Keeps an agent marked unattended until it is dropped (the end of the child's task).
pub struct UnattendedMark {
    runtime: Arc<ApprovalRuntime>,
    agent_id: String,
}

impl Drop for UnattendedMark {
    fn drop(&mut self) {
        self.runtime
            .unattended
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.agent_id);
    }
}

impl ApprovalRuntime {
    /// Mark the child `agent_id` as running unattended work until the returned mark drops.
    #[must_use]
    pub fn mark_unattended(self: &Arc<Self>, agent_id: &str) -> UnattendedMark {
        self.unattended
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(agent_id.to_owned());
        UnattendedMark {
            runtime: Arc::clone(self),
            agent_id: agent_id.to_owned(),
        }
    }

    /// Whether `agent_id` is a child marked unattended.
    pub fn is_unattended_agent(&self, agent_id: &str) -> bool {
        self.unattended
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(agent_id)
    }

    /// Whether `source` is a child marked unattended.
    pub fn is_unattended_source(&self, source: &ApprovalSource) -> bool {
        matches!(
            source,
            ApprovalSource::ForegroundSubagent { .. } | ApprovalSource::BackgroundAgent { .. }
        ) && self.is_unattended_agent(source.conversation_id())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let mut grants = SessionApprovalSet::default();
        if loaded {
            grants.always_tools.insert("Bash".into());
        }
        let saves = Arc::new(Saves::default());
        let runtime = ApprovalRuntime::with_standing_grants(16, saves.clone(), policy, grants);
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
        // A child is known by its mark, for as long as the mark lasts.
        assert!(!waits(&runtime, child("kid"), false, false).await);
        let mark = runtime.mark_unattended("kid");
        assert!(waits(&runtime, child("kid"), false, false).await);
        assert!(!waits(&runtime, child("other"), false, false).await);
        drop(mark);
        assert!(!waits(&runtime, child("kid"), false, false).await);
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
    async fn unattended_work_keeps_the_subagent_policy_it_has_today() {
        let (runtime, _) = runtime(AutoApprovePolicy::Allow, false);
        let _mark = runtime.mark_unattended("kid");
        assert!(
            !waits(&runtime, child("kid"), false, false).await,
            "auto_approve = allow still answers a child"
        );
    }
}
