//! MCP adapter module — client, config parsers, lifecycle, reconnect.
#![cfg(feature = "mcp")]

pub mod child_handle;
pub mod client;
pub mod error;
pub mod http;
pub mod lazy_connect;
pub mod lifecycle;
pub mod mcp_provider;
#[cfg(feature = "mcp-oauth")]
pub mod oauth;
pub mod profile_config;
pub mod reconnect;
pub mod task_driver;
pub mod task_transport;
pub mod tasks;
pub mod tool_projection;
pub mod warm_pool;
pub mod workspace_config;

#[cfg(test)]
mod arch_guards {
    //! src/-resident architecture guards for Story 17.5a. These pin the
    //! layering the story mandates (R-4 / ADR-17-5-01 D2) and the anti-
    //! patterns the 17.4b review burned us with (R-6).

    use std::path::PathBuf;

    fn mcp_adapter_sources() -> Vec<(PathBuf, String)> {
        fn walk(dir: &std::path::Path, out: &mut Vec<(PathBuf, String)>) {
            for entry in std::fs::read_dir(dir).expect("mcp adapter dir") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    let source = std::fs::read_to_string(&path).expect("readable source");
                    out.push((path, source));
                }
            }
        }
        let mut sources = Vec::new();
        walk(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/adapters/mcp"),
            &mut sources,
        );
        sources
    }

    /// Production code only: everything before the `#[cfg(test)]` module,
    /// with `//` line comments stripped (the guards target USES, not the
    /// doc comments that legitimately name the banned shapes).
    fn production_code(source: &str) -> String {
        let production = source.split("#[cfg(test)]").next().unwrap_or(source);
        production
            .lines()
            .map(|line| line.split("//").next().unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// R-4: `adapters/mcp` production code NEVER imports `infrastructure/`.
    /// Journal access goes through `RoomJournal`; lifecycle through
    /// `TaskNodes`/`SupervisedNodes`. (Test fixtures MAY build a real
    /// `NodeTree`/`NodeJournal` — the a2a double pattern — so only
    /// production code is scanned.)
    #[test]
    fn mcp_adapter_production_code_never_imports_infrastructure() {
        for (path, source) in mcp_adapter_sources() {
            let production = production_code(&source);
            assert!(
                !production.contains("crate::infrastructure"),
                "{}: adapters/mcp must reach infrastructure through domain \
                 ports only (R-4 / ADR-17-5-01 D2)",
                path.display()
            );
        }
    }

    /// R-6: the fire-and-forget `NodeTree::set_state` shim is never called
    /// from `adapters/mcp`. The only `set_state(` permitted in production
    /// code is the adapter's OWN connection-state setter
    /// (`self.set_state(McpConnectionState::…)`), an unrelated method.
    #[test]
    fn mcp_adapter_never_calls_the_set_state_shim() {
        for (path, source) in mcp_adapter_sources() {
            let production = production_code(&source);
            let mut rest = production.as_str();
            while let Some(idx) = rest.find("set_state(") {
                let before = &rest[..idx];
                let after = &rest[idx + "set_state(".len()..];
                if before.ends_with("try_")
                    || before.trim_end().ends_with("fn")
                    || after.starts_with("McpConnectionState")
                {
                    // try_set_state (the only legal lifecycle path), a
                    // method DEFINITION, or the adapter's own
                    // connection-state setter — all fine.
                    rest = after;
                    continue;
                }
                panic!(
                    "{}: bare `set_state(` found — lifecycle mutation goes \
                     through `try_set_state` exclusively (R-6)",
                    path.display()
                );
            }
        }
    }

    /// AC2 (structural half) / R-3: no per-connection session state may
    /// participate in task identity. The SDK owns HTTP session headers.
    #[test]
    fn mcp_adapter_never_reads_session_headers() {
        // Scan production code (comments + the `#[cfg(test)]` module stripped
        // by `production_code`).
        const SESSION_MARKERS: &[&str] = &["Mcp-Session-Id", "session_id", "sessionId"];
        for (path, source) in mcp_adapter_sources() {
            let production = production_code(&source);
            for marker in SESSION_MARKERS {
                assert!(
                    !production.contains(marker),
                    "{}: task identity must not consult session state (`{marker}`) (AC2/R-3)",
                    path.display()
                );
            }
        }
    }

    /// The captured independent-peer task response must survive the SDK's
    /// untagged result decoding as a task, rather than an empty completion.
    #[test]
    fn captured_task_response_decodes_as_a_task() {
        use rmcp::model::{JsonRpcMessage, ServerJsonRpcMessage, ServerResult};

        let message: ServerJsonRpcMessage =
            serde_json::from_str(include_str!("../../../tests/fixtures/mcp/create_task.json"))
                .expect("captured task response");
        match message {
            JsonRpcMessage::Response(response) => match response.result {
                ServerResult::CreateTaskResult(task) => {
                    assert_eq!(task.task.task_id, "task-d797c26a4380af43f1f653b9");
                }
                other => panic!("task response decoded as {other:?}"),
            },
            other => panic!("expected task response, got {other:?}"),
        }
    }
}

use crate::domain::models::{McpServerSpec, McpTransport};

/// Merge workspace and profile MCP server specs.
///
/// **Precedence rule:** workspace entries override profile entries by server name;
/// distinct names are additive. This matches the figment layer precedence
/// (workspace = layer 3, profile = layer 6 per Story 8.1).
///
/// Emits transport warnings for non-stdio servers (AC-1 P-5).
pub fn merge_mcp_specs(
    workspace: Vec<McpServerSpec>,
    profile: Vec<McpServerSpec>,
) -> Vec<McpServerSpec> {
    let mut merged: std::collections::BTreeMap<String, McpServerSpec> =
        std::collections::BTreeMap::new();

    // Profile entries first (lower precedence)
    for spec in profile {
        merged.insert(spec.id.clone(), spec);
    }

    // Workspace entries override (higher precedence)
    for spec in workspace {
        merged.insert(spec.id.clone(), spec);
    }

    merged.into_values().collect()
}

/// Why an `sse` server never connects. One text for the connect refusal and the startup warning.
pub(crate) const SSE_UNSUPPORTED: &str = "SSE transport is not supported (the MCP spec deprecated it on 2025-03-26). Use a proxy like mcp-proxy, or update the server to Streamable HTTP.";

fn sse_warning(server_id: &str) -> String {
    format!("MCP server '{server_id}': {SSE_UNSUPPORTED}")
}

/// Emit startup warnings for transports that will not connect.
///
/// ⚠ Story 9.9 (ruling A10) corrected this doc comment. It used to read *"Emit
/// startup SystemNotice warnings…"* while the body only ever called
/// `tracing::warn!`, which reaches `~/.rustain/rustain.log` and **never the
/// TUI**. Story 9.1's AC-1 promised a `SystemNotice`; what shipped was a log
/// line. The claim is now narrowed to what the code does. The one warning in
/// this story that an operator must actually SEE — D2's plaintext non-loopback
/// notice — is emitted from `McpClientAdapter::connect` on the real
/// `AppEvent::SystemNotice` channel instead (AC9).
///
/// ⛔ The `Http` arm is gone: Story 9.9 makes Streamable HTTP a first-class
/// transport, so a log line telling the operator it is "deferred to a later
/// Epic 9 story" would name this story as its own blocker.
pub fn emit_transport_warnings(specs: &[McpServerSpec]) {
    for spec in specs {
        match spec.transport {
            McpTransport::Sse => tracing::warn!("{}", sse_warning(&spec.id)),
            McpTransport::Stdio | McpTransport::Http => {}
        }
    }
}

/// One notice per static-token variable that more than one effective profile
/// HTTP server maps to.
///
/// Server ids differ in characters the variable name flattens (`a-b`, `a_b`
/// both read `RUSTAIN_MCP_HTTP_AUTH_TOKEN_A_B`), so two destinations the
/// operator wrote in the profile would receive one token. Both stay connected
/// as before; the notice only replaces the silence. A variable that is unset or
/// blank attaches nothing and is not reported, and a spec whose transport
/// fields do not validate never connects and is skipped. The text names the
/// ids and the
/// variable's name, never its value.
pub fn static_token_collision_notices(specs: &[McpServerSpec]) -> Vec<String> {
    let mut by_variable: std::collections::BTreeMap<String, Vec<&str>> =
        std::collections::BTreeMap::new();
    for spec in specs {
        if spec.transport == McpTransport::Http
            && spec.validate_transport_fields().is_ok()
            && matches!(
                spec.source,
                crate::domain::models::McpServerSource::Profile { .. }
            )
        {
            by_variable
                .entry(http::auth_token_env_for(&spec.id))
                .or_default()
                .push(spec.id.as_str());
        }
    }
    by_variable
        .into_iter()
        .filter(|(variable, ids)| {
            ids.len() > 1
                && std::env::var(variable) // CONFORMANCE_EXCEPTION: adapters/mcp cannot import the infrastructure wrapper
                    .is_ok_and(|value| !value.trim().is_empty())
        })
        .map(|(variable, ids)| {
            let ids = ids
                .iter()
                .map(|id| format!("'{id}'"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "MCP servers {ids} map to the same static token variable {variable}, so each receives the same token."
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{McpServerSource, McpTransport};

    fn dummy_spec(id: &str, source: McpServerSource) -> McpServerSpec {
        McpServerSpec {
            id: id.to_string(),
            transport: McpTransport::Stdio,
            command: Some("cmd".into()),
            args: vec![],
            env: std::collections::BTreeMap::new(),
            url: None,
            persistent: false,
            source,
        }
    }

    #[test]
    fn test_merge_workspace_wins() {
        let profile = vec![dummy_spec(
            "pg",
            McpServerSource::Profile {
                profile_name: "coding".into(),
            },
        )];
        let mut workspace = vec![dummy_spec("pg", McpServerSource::Workspace)];
        workspace[0].command = Some("workspace-cmd".into());

        let merged = merge_mcp_specs(workspace, profile);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].command.as_deref(), Some("workspace-cmd"));
        assert_eq!(merged[0].source, McpServerSource::Workspace);
    }

    #[test]
    fn test_merge_additive() {
        let profile = vec![dummy_spec(
            "pg",
            McpServerSource::Profile {
                profile_name: "coding".into(),
            },
        )];
        let workspace = vec![dummy_spec("git", McpServerSource::Workspace)];

        let merged = merge_mcp_specs(workspace, profile);
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn test_merge_empty() {
        let merged = merge_mcp_specs(vec![], vec![]);
        assert!(merged.is_empty());
    }

    #[test]
    fn story21_14_the_sse_refusal_and_warning_texts_are_pinned() {
        assert_eq!(
            SSE_UNSUPPORTED,
            "SSE transport is not supported (the MCP spec deprecated it on 2025-03-26). Use a proxy like mcp-proxy, or update the server to Streamable HTTP."
        );
        assert_eq!(
            sse_warning("docs"),
            "MCP server 'docs': SSE transport is not supported (the MCP spec deprecated it on 2025-03-26). Use a proxy like mcp-proxy, or update the server to Streamable HTTP."
        );
    }
}
