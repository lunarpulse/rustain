//! TOML-based persistence adapter for approval rules.
//!
//! Writes to:
//! - `~/.rustain/config.toml` for tool/server scopes
//! - `{workspace}/.rustain/permissions.toml` for path scopes (not for a [`Self::user_only`] adapter)

use std::path::PathBuf;
use tokio::sync::Mutex;

use async_trait::async_trait;

use crate::domain::errors::ApprovalPersistenceError;
use crate::domain::models::ApprovalScope;
use crate::domain::ports::ApprovalPersistencePort;
use crate::domain::services::approval_runtime::SessionApprovalSet;

/// TOML persistence adapter with per-target-file locking.
pub struct ApprovalPersistenceToml {
    user_config_path: PathBuf,
    /// `None`: the workspace is not read and no path scope is saved.
    workspace_rules_path: Option<PathBuf>,
    user_lock: Mutex<()>,
    workspace_lock: Mutex<()>,
}

impl ApprovalPersistenceToml {
    pub fn new(user_config_path: PathBuf, workspace_rules_path: PathBuf) -> Self {
        Self {
            user_config_path,
            workspace_rules_path: Some(workspace_rules_path),
            user_lock: Mutex::new(()),
            workspace_lock: Mutex::new(()),
        }
    }

    /// An adapter over the operator's user config alone: a file inside the workspace is not the
    /// operator's, so it is never read as a grant and nothing is saved to it.
    pub fn user_only(user_config_path: PathBuf) -> Self {
        Self {
            user_config_path,
            workspace_rules_path: None,
            user_lock: Mutex::new(()),
            workspace_lock: Mutex::new(()),
        }
    }
}

impl ApprovalPersistenceToml {
    /// What [`ApprovalPersistencePort::load`] reads, for a caller that cannot await (the
    /// daemon's runtime factory).
    pub fn load_blocking(&self) -> SessionApprovalSet {
        let mut set = SessionApprovalSet::default();
        merge_user_config(
            &mut set,
            read_or_warn(
                std::fs::read_to_string(&self.user_config_path),
                &self.user_config_path,
                "user config",
            ),
        );
        if let Some(rules) = &self.workspace_rules_path {
            merge_workspace_rules(
                &mut set,
                read_or_warn(std::fs::read_to_string(rules), rules, "workspace rules"),
            );
        }
        set
    }
}

fn read_or_warn(
    read: std::io::Result<String>,
    path: &std::path::Path,
    what: &str,
) -> Option<String> {
    match read {
        Ok(content) => Some(content),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            tracing::warn!("Cannot read {what} ({}): {e}", path.display());
            None
        }
    }
}

/// `[permissions] always_tools` / `always_servers` of the user config.
fn merge_user_config(set: &mut SessionApprovalSet, content: Option<String>) {
    let Some(content) = content else { return };
    let table = match content.parse::<toml::Table>() {
        Ok(table) => table,
        Err(e) => {
            tracing::warn!("Malformed user config TOML: {}", e);
            return;
        }
    };
    let Some(permissions) = table.get("permissions").and_then(|v| v.as_table()) else {
        return;
    };
    let names = |key: &str| {
        permissions
            .get(key)
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    set.always_tools.extend(names("always_tools"));
    set.always_servers.extend(names("always_servers"));
}

/// The `allow` rules of the workspace rules file.
fn merge_workspace_rules(set: &mut SessionApprovalSet, content: Option<String>) {
    let Some(content) = content else { return };
    let table = match content.parse::<toml::Table>() {
        Ok(table) => table,
        Err(e) => {
            tracing::warn!("Malformed workspace permissions TOML: {}", e);
            return;
        }
    };
    for rule in table
        .get("rules")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|r| r.as_table())
    {
        if let (Some(pattern), Some("allow")) = (
            rule.get("pattern").and_then(|v| v.as_str()),
            rule.get("action").and_then(|v| v.as_str()),
        ) {
            set.always_paths.push(pattern.to_string());
        }
    }
}

#[async_trait]
impl ApprovalPersistencePort for ApprovalPersistenceToml {
    async fn load(&self) -> Result<SessionApprovalSet, ApprovalPersistenceError> {
        let mut set = SessionApprovalSet::default();
        merge_user_config(
            &mut set,
            read_or_warn(
                tokio::fs::read_to_string(&self.user_config_path).await,
                &self.user_config_path,
                "user config",
            ),
        );
        if let Some(rules) = &self.workspace_rules_path {
            merge_workspace_rules(
                &mut set,
                read_or_warn(
                    tokio::fs::read_to_string(rules).await,
                    rules,
                    "workspace rules",
                ),
            );
        }
        Ok(set)
    }

    async fn save(&self, scope: ApprovalScope) -> Result<(), ApprovalPersistenceError> {
        let saved = self.save_scope(scope.clone()).await;
        if let Err(error) = &saved {
            tracing::warn!(?scope, %error, "an always-allow grant was not saved; it holds for this session only");
        }
        saved
    }
}

impl ApprovalPersistenceToml {
    async fn save_scope(&self, scope: ApprovalScope) -> Result<(), ApprovalPersistenceError> {
        match scope {
            ApprovalScope::Tool(_) | ApprovalScope::Server(_) => {
                let _guard = self.user_lock.lock().await;
                // A config.toml that is a link is written where it points: renaming over the
                // name would replace the link with a plain file and leave its source stale.
                let linked = tokio::fs::canonicalize(&self.user_config_path)
                    .await
                    .unwrap_or_else(|_| self.user_config_path.clone());
                let path = &linked;
                let parent = path.parent().ok_or_else(|| {
                    ApprovalPersistenceError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "config path has no parent directory",
                    ))
                })?;
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(ApprovalPersistenceError::Io)?;

                let mut table = match tokio::fs::read_to_string(path).await {
                    Ok(content) => content.parse::<toml::Table>().map_err(|e| {
                        tracing::warn!("Existing config parse failed, aborting save: {}", e);
                        ApprovalPersistenceError::Toml(e)
                    })?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
                    Err(e) => return Err(ApprovalPersistenceError::Io(e)),
                };

                let permissions = table
                    .entry("permissions")
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                let perms_table = permissions.as_table_mut().unwrap();

                match scope {
                    ApprovalScope::Tool(tool_name) => {
                        let tools = perms_table
                            .entry("always_tools")
                            .or_insert_with(|| toml::Value::Array(toml::value::Array::new()));
                        let arr = tools.as_array_mut().unwrap();
                        if !arr.iter().any(|v| v.as_str() == Some(&tool_name)) {
                            arr.push(toml::Value::String(tool_name));
                        }
                    }
                    ApprovalScope::Server(server_id) => {
                        let servers = perms_table
                            .entry("always_servers")
                            .or_insert_with(|| toml::Value::Array(toml::value::Array::new()));
                        let arr = servers.as_array_mut().unwrap();
                        if !arr.iter().any(|v| v.as_str() == Some(&server_id)) {
                            arr.push(toml::Value::String(server_id));
                        }
                    }
                    _ => unreachable!(),
                }

                let content = toml::to_string_pretty(&table)?;
                let temp = tempfile::NamedTempFile::new_in(parent)?;
                tokio::fs::write(temp.path(), content)
                    .await
                    .map_err(ApprovalPersistenceError::Io)?;
                temp.persist(path)
                    .map_err(|e| ApprovalPersistenceError::Io(e.error))?;
                Ok(())
            }
            ApprovalScope::PathPrefix(pattern) => {
                let _guard = self.workspace_lock.lock().await;
                let Some(path) = &self.workspace_rules_path else {
                    return Err(ApprovalPersistenceError::Io(std::io::Error::new(
                        std::io::ErrorKind::Unsupported,
                        "this adapter saves no workspace rules",
                    )));
                };
                let parent = path.parent().ok_or_else(|| {
                    ApprovalPersistenceError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "rules path has no parent directory",
                    ))
                })?;
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(ApprovalPersistenceError::Io)?;

                let mut table = match tokio::fs::read_to_string(path).await {
                    Ok(content) => content.parse::<toml::Table>().map_err(|e| {
                        tracing::warn!("Existing rules parse failed, aborting save: {}", e);
                        ApprovalPersistenceError::Toml(e)
                    })?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
                    Err(e) => return Err(ApprovalPersistenceError::Io(e)),
                };

                let rules = table
                    .entry("rules")
                    .or_insert_with(|| toml::Value::Array(toml::value::Array::new()));
                let arr = rules.as_array_mut().unwrap();
                let already_exists = arr.iter().any(|v| {
                    v.as_table()
                        .map(|t| {
                            t.get("pattern").and_then(|v| v.as_str()) == Some(&pattern)
                                && t.get("scope").and_then(|v| v.as_str()) == Some("path")
                        })
                        .unwrap_or(false)
                });
                if !already_exists {
                    let new_rule = toml::Table::from_iter([
                        ("pattern".to_string(), toml::Value::String(pattern)),
                        (
                            "action".to_string(),
                            toml::Value::String("allow".to_string()),
                        ),
                        ("scope".to_string(), toml::Value::String("path".to_string())),
                    ]);
                    arr.push(toml::Value::Table(new_rule));
                }

                let content = toml::to_string_pretty(&table)?;
                let temp = tempfile::NamedTempFile::new_in(parent)?;
                tokio::fs::write(temp.path(), content)
                    .await
                    .map_err(ApprovalPersistenceError::Io)?;
                temp.persist(path)
                    .map_err(|e| ApprovalPersistenceError::Io(e.error))?;
                Ok(())
            }
        }
    }
}
