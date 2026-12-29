//! The one way a runtime that answers permission cards gets its standing grants.
//!
//! The standalone terminal and the daemon both build their `ApprovalRuntime` here: it starts
//! with the operator's `[permissions] always_tools` / `always_servers` and the workspace
//! allow rules, and an `a` on a card is saved back through the same persistence (tool and
//! server scopes to the user `config.toml`, path scopes to `.rustain/permissions.toml`).
//! Which turns a standing grant answers is the runtime's rule, not this module's.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::adapters::approval_persistence_toml::ApprovalPersistenceToml;
use crate::domain::models::AutoApprovePolicy;
use crate::domain::services::approval_runtime::{ApprovalRuntime, SessionApprovalSet};
use crate::infrastructure::permission_rules;

/// The workspace rules file (`.rustain/permissions.toml`).
pub fn workspace_rules_path(workspace: &Path) -> PathBuf {
    workspace.join(".rustain").join("permissions.toml")
}

/// A runtime holding the grants saved in `user_config` and the rules of `workspace`.
pub fn approval_runtime(
    user_config: PathBuf,
    workspace: &Path,
    event_capacity: usize,
    subagent_policy: AutoApprovePolicy,
) -> Arc<ApprovalRuntime> {
    let workspace_rules = workspace_rules_path(workspace);
    let persistence = Arc::new(ApprovalPersistenceToml::new(
        user_config.clone(),
        workspace_rules.clone(),
    ));
    let mut grants = SessionApprovalSet::default();
    merge(&mut grants, persistence.load_blocking());
    if let Ok(rules) = permission_rules::load_rules(&user_config, &workspace_rules) {
        merge(&mut grants, rules.seed_session());
    }
    ApprovalRuntime::with_standing_grants(event_capacity, persistence, subagent_policy, grants)
}

fn merge(into: &mut SessionApprovalSet, from: SessionApprovalSet) {
    into.always_tools.extend(from.always_tools);
    into.always_servers.extend(from.always_servers);
    for path in from.always_paths {
        if !into.always_paths.contains(&path) {
            into.always_paths.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{
        ApprovalOutcome, ApprovalScope, ApprovalSource, PermissionResolution, ToolRisk,
    };

    async fn waits(runtime: &ApprovalRuntime, tool: &str, server: Option<&str>) -> bool {
        let (id, _rx) = runtime
            .request(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c".into(),
                },
                tool.into(),
                serde_json::json!({"command": "ls"}),
                ToolRisk::Elevated,
                server,
                None,
            )
            .await;
        id.is_some()
    }

    fn runtime(config: &Path, workspace: &Path) -> Arc<ApprovalRuntime> {
        approval_runtime(config.to_path_buf(), workspace, 16, AutoApprovePolicy::Ask)
    }

    #[tokio::test]
    async fn the_config_and_the_workspace_rules_are_standing_from_the_first_call() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            "[permissions]\nalways_tools = [\"Bash\"]\nalways_servers = [\"github\"]\n",
        )
        .unwrap();
        let rules = workspace_rules_path(dir.path());
        std::fs::create_dir_all(rules.parent().unwrap()).unwrap();
        std::fs::write(
            &rules,
            "[[rules]]\npattern = \"Edit:*\"\naction = \"allow\"\nscope = \"tool\"\n",
        )
        .unwrap();
        let runtime = runtime(&config, dir.path());
        assert!(!waits(&runtime, "Bash", None).await);
        assert!(!waits(&runtime, "mcp__call", Some("github")).await);
        assert!(!waits(&runtime, "Edit", None).await);
        assert!(waits(&runtime, "Write", None).await);
    }

    #[tokio::test]
    async fn an_always_is_saved_beside_the_rest_of_the_config_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            "model = \"m\"\n\n[permissions]\nmode = \"normal\"\nalways_tools = [\"Read\"]\n",
        )
        .unwrap();
        let first = runtime(&config, dir.path());
        let (id, _rx) = first
            .request(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c".into(),
                },
                "Bash".into(),
                serde_json::json!({"command": "ls"}),
                ToolRisk::Elevated,
                None,
                None,
            )
            .await;
        first
            .resolve(
                &id.expect("a card"),
                ApprovalOutcome::AlwaysAndSave {
                    scope: ApprovalScope::Tool("Bash".into()),
                },
                PermissionResolution::Operator,
            )
            .await;

        let saved: toml::Table = std::fs::read_to_string(&config).unwrap().parse().unwrap();
        assert_eq!(saved["model"].as_str(), Some("m"));
        let permissions = saved["permissions"].as_table().unwrap();
        assert_eq!(permissions["mode"].as_str(), Some("normal"));
        let tools: Vec<_> = permissions["always_tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(tools, ["Read", "Bash"]);

        // A second runtime stands for the daemon after a restart.
        let second = runtime(&config, dir.path());
        assert!(!waits(&second, "Bash", None).await);
        assert!(!waits(&second, "Read", None).await);
    }
}
