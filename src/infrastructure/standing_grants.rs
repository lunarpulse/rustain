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

/// The host that asks for the runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    /// The standalone terminal: the user config and the workspace rules are grants, and a
    /// child agent of an operator turn is answered by them.
    Terminal,
    /// The daemon: only the user config is the operator's. A workspace file is not (a tool
    /// can write it, and the next start would turn that write into a grant), and no child
    /// agent is answered by a grant, because the daemon cannot tell an operator's child from
    /// one that cron or channel work started.
    Daemon,
}

/// The workspace rules file (`.rustain/permissions.toml`).
pub fn workspace_rules_path(workspace: &Path) -> PathBuf {
    workspace.join(".rustain").join("permissions.toml")
}

/// A runtime holding the grants `host` takes from `user_config` (and, for the terminal, from
/// the rules of `workspace`).
pub fn approval_runtime(
    host: Host,
    user_config: PathBuf,
    workspace: &Path,
    event_capacity: usize,
    subagent_policy: AutoApprovePolicy,
) -> Arc<ApprovalRuntime> {
    let mut grants = SessionApprovalSet::default();
    let persistence = match host {
        Host::Terminal => {
            let workspace_rules = workspace_rules_path(workspace);
            let persistence = Arc::new(ApprovalPersistenceToml::new(
                user_config.clone(),
                workspace_rules.clone(),
            ));
            merge(&mut grants, persistence.load_blocking());
            if let Ok(rules) = permission_rules::load_rules(&user_config, &workspace_rules) {
                merge(&mut grants, rules.seed_session());
            }
            persistence
        }
        Host::Daemon => {
            let persistence = Arc::new(ApprovalPersistenceToml::user_only(user_config));
            merge(&mut grants, persistence.load_blocking());
            persistence
        }
    };
    ApprovalRuntime::with_standing_grants(
        event_capacity,
        persistence,
        subagent_policy,
        grants,
        host == Host::Terminal,
    )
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
        approval_runtime(
            Host::Terminal,
            config.to_path_buf(),
            workspace,
            16,
            AutoApprovePolicy::Ask,
        )
    }

    fn daemon_runtime(config: &Path, workspace: &Path) -> Arc<ApprovalRuntime> {
        approval_runtime(
            Host::Daemon,
            config.to_path_buf(),
            workspace,
            16,
            AutoApprovePolicy::Ask,
        )
    }

    #[tokio::test]
    async fn the_config_and_the_workspace_rules_are_standing_from_the_first_call() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            "[permissions]\nalways_tools = [\"Bash\"]\nalways_servers = [\"mcp__github\"]\n",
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
        assert!(!waits(&runtime, "create_issue", Some("mcp__github")).await);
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

#[cfg(test)]
mod daemon_tests {
    use super::*;
    use crate::domain::models::{
        ApprovalOutcome, ApprovalScope, ApprovalSource, PermissionResolution, ToolRisk,
    };

    fn daemon_runtime(config: &Path, workspace: &Path) -> Arc<ApprovalRuntime> {
        approval_runtime(
            Host::Daemon,
            config.to_path_buf(),
            workspace,
            16,
            AutoApprovePolicy::Ask,
        )
    }

    async fn card(
        runtime: &ApprovalRuntime,
        tool: &str,
    ) -> Option<crate::domain::models::RequestId> {
        let (id, _rx) = runtime
            .request(
                ApprovalSource::ForegroundTurn {
                    conversation_id: "c".into(),
                },
                tool.into(),
                serde_json::json!({"command": "ls"}),
                ToolRisk::Elevated,
                None,
                None,
            )
            .await;
        id
    }

    /// A tool can write `.rustain/permissions.toml`; the daemon must not turn that write into
    /// a grant at its next start. The terminal's own reading of the file is unchanged.
    #[tokio::test]
    async fn the_daemon_takes_grants_from_the_user_config_and_never_from_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "[permissions]\nalways_tools = [\"Read\"]\n").unwrap();
        let rules = workspace_rules_path(dir.path());
        std::fs::create_dir_all(rules.parent().unwrap()).unwrap();
        std::fs::write(
            &rules,
            "[[rules]]\npattern = \"Bash:*\"\naction = \"allow\"\nscope = \"tool\"\n\n\
             [[rules]]\npattern = \"src/**\"\naction = \"allow\"\nscope = \"path\"\n",
        )
        .unwrap();
        let daemon = daemon_runtime(&config, dir.path());
        assert!(
            card(&daemon, "Read").await.is_none(),
            "the user config answers"
        );
        assert!(
            card(&daemon, "Bash").await.is_some(),
            "a workspace rule does not"
        );
        let session = daemon.snapshot_session().await;
        assert!(session.always_paths.is_empty(), "{session:?}");
        // The terminal reads the same file as before.
        let terminal = approval_runtime(
            Host::Terminal,
            config,
            dir.path(),
            16,
            AutoApprovePolicy::Ask,
        );
        assert!(card(&terminal, "Bash").await.is_none());
    }

    /// The daemon saves an `a` to the user config, and a path grant has nowhere to go.
    #[tokio::test]
    async fn the_daemon_saves_an_always_to_the_user_config_and_no_path_to_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "").unwrap();
        let runtime = daemon_runtime(&config, dir.path());
        let id = card(&runtime, "Bash").await.expect("a card");
        runtime
            .resolve(
                &id,
                ApprovalOutcome::AlwaysAndSave {
                    scope: ApprovalScope::Tool("Bash".into()),
                },
                PermissionResolution::Operator,
            )
            .await;
        assert!(std::fs::read_to_string(&config).unwrap().contains("Bash"));
        assert!(
            card(&daemon_runtime(&config, dir.path()), "Bash")
                .await
                .is_none()
        );
        let id = card(&runtime, "Edit").await.expect("a card");
        runtime
            .resolve(
                &id,
                ApprovalOutcome::AlwaysAndSave {
                    scope: ApprovalScope::PathPrefix("src/**".into()),
                },
                PermissionResolution::Operator,
            )
            .await;
        assert!(!workspace_rules_path(dir.path()).exists());
    }

    /// A `config.toml` that is a link is written where it points; the link stays a link.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_saved_always_follows_a_symlinked_config_to_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("dotfiles");
        std::fs::create_dir_all(&target_dir).unwrap();
        let target = target_dir.join("rustain.toml");
        std::fs::write(&target, "model = \"m\"\n").unwrap();
        let config = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &config).unwrap();
        let runtime = daemon_runtime(&config, dir.path());
        let id = card(&runtime, "Bash").await.expect("a card");
        runtime
            .resolve(
                &id,
                ApprovalOutcome::AlwaysAndSave {
                    scope: ApprovalScope::Tool("Bash".into()),
                },
                PermissionResolution::Operator,
            )
            .await;
        assert!(std::fs::symlink_metadata(&config).unwrap().is_symlink());
        let written = std::fs::read_to_string(&target).unwrap();
        assert!(
            written.contains("Bash") && written.contains("model"),
            "{written}"
        );
    }
}
