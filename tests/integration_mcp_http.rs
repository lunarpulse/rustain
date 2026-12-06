//! Story 9.9 — the MCP Streamable HTTP client transport, end to end.
//!
//! Every keystone here enters through the production front door,
//! `McpClientAdapter::connect()` (and, for the retry envelope,
//! `lazy_connect::lazy_connect_all` — the real caller). ⛔ None of them
//! constructs an rmcp transport and calls `serve_with_ct` directly: that would
//! prove rmcp works, not that rustain wired it (authoring-rules Rule 2).
//!
//! The HTTP server is `common::fake_mcp_http_server` — in-process, bound to
//! `127.0.0.1:0`, deterministic. ⛔ No test here dials a real MCP server or
//! reaches the network; AC11's real-server evidence is a manual receipt in the
//! story record, deliberately not a `#[test]`.

#![cfg(all(feature = "mcp", feature = "test-fake-mcp"))]

use crate::common;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use common::fake_mcp_http_server::{
    CallBehaviour, FakeHttpConfig, FakeHttpMcpServer, GetBehaviour, InitBehaviour, ListBehaviour,
};
use rustain::adapters::mcp::client::McpClientAdapter;
use rustain::adapters::mcp::error::{HttpFailureKind, McpError};
use rustain::adapters::mcp::http::auth_token_env_for;
use rustain::adapters::mcp::lazy_connect::lazy_connect_all;
use rustain::adapters::mcp::lifecycle::shutdown_all_clients;
use rustain::adapters::mcp::task_driver::mint_mcp_node_id;
use rustain::adapters::mcp::tool_projection::project_tool;
use rustain::domain::events::AppEvent;
use rustain::domain::models::tool_call::ApprovalSource;
use rustain::domain::models::{
    ApprovalOutcome, ApprovalScope, HealthLevel, McpConnectionState, McpServerSource,
    McpServerSpec, McpTransport, NoticeLevel, ToolRisk,
};
use tokio_util::sync::CancellationToken;

type Events = tokio::sync::mpsc::UnboundedReceiver<AppEvent>;

fn http_spec(id: &str, url: &str) -> McpServerSpec {
    McpServerSpec {
        id: id.to_string(),
        transport: McpTransport::Http,
        command: None,
        args: vec![],
        env: BTreeMap::new(),
        url: Some(url.to_string().into()),
        persistent: false,
        source: McpServerSource::Workspace,
    }
}

fn stdio_spec(id: &str) -> McpServerSpec {
    McpServerSpec {
        id: id.to_string(),
        transport: McpTransport::Stdio,
        command: Some(common::fake_mcp_binary().to_string_lossy().into_owned()),
        args: vec![],
        env: BTreeMap::new(),
        url: None,
        persistent: false,
        source: McpServerSource::Workspace,
    }
}

fn adapter(spec: McpServerSpec) -> (Arc<McpClientAdapter>, Events) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
    let client = Arc::new(McpClientAdapter::new(spec, Some(tx)));
    client.set_self_weak(Arc::downgrade(&client));
    (client, rx)
}

fn drain(rx: &mut Events) -> Vec<AppEvent> {
    let mut out = Vec::new();
    while let Ok(event) = rx.try_recv() {
        out.push(event);
    }
    out
}

fn notices(events: &[AppEvent]) -> Vec<(NoticeLevel, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            AppEvent::SystemNotice { level, message, .. } => Some((*level, message.clone())),
            _ => None,
        })
        .collect()
}

fn state_changes(events: &[AppEvent]) -> Vec<McpConnectionState> {
    events
        .iter()
        .filter_map(|event| match event {
            AppEvent::McpConnectionStateChanged { state, .. } => Some(state.clone()),
            _ => None,
        })
        .collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// AC1 — a `transport = "http"` server with a `url` connects, lists, and
// projects exactly as stdio.
// ─────────────────────────────────────────────────────────────────────────────

/// Front door: `connect()`. Positive control: the SAME catalogue driven over
/// stdio and over HTTP in one test must project identically — parity is the
/// claim, so both legs run.
#[tokio::test]
async fn ac1_http_connects_and_projects_the_same_catalogue_as_stdio() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let (http_client, _http_rx) = adapter(http_spec("remote", &server.url()));
    http_client
        .connect()
        .await
        .expect("http connect must succeed");

    let (stdio_client, _stdio_rx) = adapter(stdio_spec("remote"));
    stdio_client
        .connect()
        .await
        .expect("stdio connect must succeed");

    let project = |client: &McpClientAdapter| {
        let mut projected: Vec<_> = client
            .cached_tools()
            .expect("a connected client caches its tools")
            .iter()
            .filter_map(|tool| project_tool("remote", tool))
            .map(|def| {
                (
                    def.name,
                    def.description,
                    def.input_schema,
                    def.parallel_safe,
                )
            })
            .collect();
        projected.sort_by(|a, b| a.0.cmp(&b.0));
        projected
    };

    let over_http = project(&http_client);
    let over_stdio = project(&stdio_client);

    assert_eq!(
        over_http.iter().map(|t| t.0.clone()).collect::<Vec<_>>(),
        vec![
            "mcp__remote__add".to_string(),
            "mcp__remote__echo".to_string()
        ],
        "HTTP tools must project through the unchanged `mcp__<server>__<tool>` naming"
    );
    assert_eq!(
        over_http, over_stdio,
        "the projected catalogue must be transport-blind — name, description, schema and \
         parallel_safe all included"
    );

    stdio_client.disconnect().await.expect("stdio disconnect");
    http_client.disconnect().await.expect("http disconnect");
}

/// A legacy HTTP peer sees the fallback offer, while `--version` describes
/// the preferred modern revision regardless of the connected peer.
#[tokio::test]
async fn the_legacy_initialize_offer_does_not_change_the_preferred_version() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let (client, _rx) = adapter(http_spec("remote", &server.url()));
    client.connect().await.expect("http connect must succeed");

    let observed = server.observations();
    assert_eq!(observed.initialize_posts, 1);
    assert_eq!(observed.initialize_protocol_versions, ["2025-11-25"]);
    let block = rustain::infrastructure::build_info::protocols();
    let mcp = block
        .iter()
        .find(|p| p.name == "mcp")
        .expect("mcp on the protocols line");
    assert_eq!(
        mcp.support,
        rustain::infrastructure::build_info::Support::Version("2026-07-28".into()),
        "the advertised preference must not depend on legacy negotiation"
    );
    client.disconnect().await.expect("http disconnect");
}

/// State flows `Connecting { attempt: 1 }` → `Connected { tool_count }`, each
/// transition observable on the production event channel.
#[tokio::test]
async fn ac1_http_state_flows_connecting_then_connected_on_the_event_channel() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let (client, mut rx) = adapter(http_spec("remote", &server.url()));
    client.connect().await.expect("http connect");

    let observed = state_changes(&drain(&mut rx));
    assert!(
        matches!(
            observed.first(),
            Some(McpConnectionState::Connecting { attempt: 1, .. })
        ),
        "first transition must be Connecting {{ attempt: 1 }}, got {observed:?}"
    );
    assert!(
        matches!(
            observed.last(),
            Some(McpConnectionState::Connected { tool_count: 2, .. })
        ),
        "last transition must be Connected with the two fixture tools, got {observed:?}"
    );
    assert!(
        matches!(
            client.state(),
            McpConnectionState::Connected { tool_count: 2, .. }
        ),
        "terminal state must be Connected"
    );
    assert_eq!(
        client.health_summary().level,
        HealthLevel::Healthy,
        "a healthy HTTP server reads Healthy in the status panel"
    );
    assert!(
        client.health_summary().metric.contains("tools: 2"),
        "positive control for AC6: a healthy server keeps the unchanged metric idiom, got {:?}",
        client.health_summary().metric
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// AC3 — invocation over HTTP round-trips through the same path as stdio.
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn ac3_http_invocation_round_trips_through_the_shared_projection() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let (http_client, _rx) = adapter(http_spec("remote", &server.url()));
    http_client.connect().await.expect("http connect");

    let over_http = http_client
        .call_tool(
            "echo",
            serde_json::json!({"text": "over http"}),
            CancellationToken::new(),
        )
        .await
        .expect("http tool call must succeed");
    assert_eq!(over_http.content, "echo: over http");
    assert!(!over_http.is_error);

    // Positive control — parity is the claim, so the stdio leg runs too.
    let (stdio_client, _stdio_rx) = adapter(stdio_spec("remote"));
    stdio_client.connect().await.expect("stdio connect");
    let over_stdio = stdio_client
        .call_tool(
            "echo",
            serde_json::json!({"text": "over http"}),
            CancellationToken::new(),
        )
        .await
        .expect("stdio tool call must succeed");
    assert_eq!(
        over_http.content, over_stdio.content,
        "both transports must render through the unchanged `project_rmcp_result`"
    );

    stdio_client.disconnect().await.expect("stdio disconnect");
    http_client.disconnect().await.expect("http disconnect");
}

#[tokio::test]
async fn http_tool_call_redirect_is_terminal_and_not_followed() {
    let destination = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let server = FakeHttpMcpServer::start(FakeHttpConfig {
        call_redirect_to: Some(destination.url()),
        ..FakeHttpConfig::healthy()
    })
    .await;
    let (client, _rx) = adapter(http_spec("remote", &server.url()));
    client.connect().await.expect("http connect");

    let error = client
        .call_tool(
            "echo",
            serde_json::json!({"text": "hello"}),
            CancellationToken::new(),
        )
        .await
        .expect_err("a redirect must be terminal");
    let diagnostic = error.to_string().to_lowercase();
    assert!(
        diagnostic.contains("redirect") || diagnostic.contains("307"),
        "the error must report the redirect: {diagnostic}"
    );
    assert_eq!(server.observations().tool_calls, 1);
    assert_eq!(destination.observations().tool_calls, 0);

    client.disconnect().await.expect("disconnect");
}

/// The persisted `AlwaysServer` approval is keyed on the server id and is
/// therefore transport-blind. Mutant: grant it for a DIFFERENT server id and the
/// HTTP call must still prompt.
#[tokio::test]
async fn ac3_always_server_approval_binds_by_server_id_not_by_transport() {
    use rustain::adapters::approval_persistence_toml::ApprovalPersistenceToml;
    use rustain::adapters::composite_toolset_adapter::CompositeToolsetAdapter;
    use rustain::adapters::noop::{NoOpSecurity, NoOpToolSet};
    use rustain::domain::models::tool_call::{ToolCall, ToolCallRequest};
    use rustain::domain::ports::ApprovalPersistencePort;
    use rustain::domain::ports::{SecurityPort, ToolSetPort};
    use rustain::domain::services::approval_runtime::ApprovalRuntime;
    use rustain::domain::services::tool_scheduler::ToolScheduler;

    let tmp = tempfile::tempdir().expect("tempdir");
    let persistence: Arc<dyn ApprovalPersistencePort> = Arc::new(ApprovalPersistenceToml::new(
        tmp.path().join("config.toml"),
        tmp.path().join("permissions.toml"),
    ));
    let runtime = ApprovalRuntime::new(16, persistence);

    let (id, _rx) = runtime
        .request(
            ApprovalSource::ForegroundTurn {
                conversation_id: "c-9-9".into(),
            },
            "mcp__remote__echo".to_string(),
            serde_json::json!({"text": "hi"}),
            ToolRisk::Elevated,
            Some("mcp__remote"),
            None,
        )
        .await;
    let id = id.expect("first HTTP-server call must take the slow path");
    runtime
        .resolve(
            &id,
            ApprovalOutcome::AlwaysAndSave {
                scope: ApprovalScope::Server("mcp__remote".into()),
            },
            rustain::domain::models::PermissionResolution::Operator,
        )
        .await;

    // Same server id → the production ToolScheduler permission chain
    // auto-approves, then CompositeToolsetAdapter dispatches the real HTTP call.
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let spec = http_spec("remote", &server.url());
    let (client, _events) = adapter(spec.clone());
    client.connect().await.expect("HTTP front door connects");
    let tools: Arc<dyn ToolSetPort> = Arc::new(CompositeToolsetAdapter::new(
        Arc::new(NoOpToolSet),
        vec![client.clone()],
        vec![spec],
        false,
        None,
        None,
        None,
    ));
    let security: Arc<dyn SecurityPort> = Arc::new(NoOpSecurity);
    let scheduler = ToolScheduler::new(security, tools, runtime.clone(), 16);
    let terminal = scheduler
        .schedule(
            ApprovalSource::ForegroundTurn {
                conversation_id: "c-9-9".into(),
            },
            vec![ToolCallRequest {
                id: "approved-http-call".into(),
                tool_name: "mcp__remote__echo".into(),
                input: serde_json::json!({"text": "hi"}),
            }],
            CancellationToken::new(),
            None,
        )
        .await;
    assert!(
        matches!(
            terminal.as_slice(),
            [ToolCall::Success { result, .. }] if result.output == "echo: hi"
        ),
        "persisted server approval must reach HTTP execution: {terminal:?}"
    );
    assert_eq!(server.observations().tool_calls, 1);

    // Mutant: a grant for a different server id must NOT cover this one.
    let (other, _rx) = runtime
        .request(
            ApprovalSource::ForegroundTurn {
                conversation_id: "c-9-9".into(),
            },
            "mcp__elsewhere__echo".to_string(),
            serde_json::json!({"text": "hi"}),
            ToolRisk::Elevated,
            Some("mcp__elsewhere"),
            None,
        )
        .await;
    assert!(
        other.is_some(),
        "an approval granted for one MCP server must not leak to another"
    );
    client.disconnect().await.expect("disconnect");
}

// ─────────────────────────────────────────────────────────────────────────────
// AC4 — ONE retry owner on the initial-connect path.
// ─────────────────────────────────────────────────────────────────────────────

/// The rmcp transport is pinned to `NeverRetry`, so when the server's standalone
/// SSE response stream closes, the client must NOT reopen it. Mutant: leave
/// `retry_config` at rmcp's default `ExponentialBackoff` → a second GET appears
/// inside a second and this turns RED.
#[tokio::test]
async fn ac4_never_retry_means_a_closed_sse_stream_is_not_reopened() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig {
        assign_session: true,
        get: GetBehaviour::OpenThenClose,
        ..FakeHttpConfig::healthy()
    })
    .await;
    let (client, _rx) = adapter(http_spec("remote", &server.url()));
    client.connect().await.expect("http connect");

    tokio::time::sleep(Duration::from_millis(1_600)).await;

    let observed = server.observations();
    assert_eq!(
        observed.get_requests, 1,
        "with NeverRetry the standalone SSE stream is opened exactly once; \
         rmcp's default ExponentialBackoff would have reopened it by now \
         (observations: {observed:?})"
    );
    client.disconnect().await.expect("http disconnect");
}

/// Positive control for the retry loop, driven through the real production
/// caller (`lazy_connect_all` → `spawn_reconnect_task`): a server that refuses
/// twice and then accepts must reach `Connected` on the THIRD attempt, and the
/// attempt counter must stop there.
///
/// ⚑ Rule 4: the assertion is on the COUNT and ORDERING of attempts the server
/// itself observed, never on a wall-clock duration.
#[tokio::test]
async fn ac4_positive_control_retry_reaches_connected_on_the_third_attempt() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig {
        refuse_initialize_times: 2,
        ..FakeHttpConfig::healthy()
    })
    .await;
    let (client, _rx) = adapter(http_spec("remote", &server.url()));

    let sink = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicBool::new(false));
    lazy_connect_all(vec![client.clone()], sink.clone(), closed).await;

    // 1s + 2s of backoff before the accepting attempt.
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline
        && !matches!(client.state(), McpConnectionState::Connected { .. })
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let observed = server.observations();
    assert!(
        matches!(client.state(), McpConnectionState::Connected { .. }),
        "the retry loop must be able to SUCCEED, not only to exhaust; state = {:?}, \
         observations = {observed:?}",
        client.state()
    );
    assert_eq!(
        observed.initialize_posts, 3,
        "exactly three initialize attempts: the direct connect plus two retries \
         ({observed:?})"
    );
    let gaps: Vec<u128> = observed
        .initialize_offsets_ms
        .windows(2)
        .map(|w| w[1] - w[0])
        .collect();
    assert!(
        gaps.len() == 2 && gaps[0] >= 900 && gaps[1] >= 1_900 && gaps[1] > gaps[0],
        "attempts must be monotonically spaced on the 1s/2s schedule, saw gaps {gaps:?}"
    );

    for handle in sink.lock().await.iter() {
        handle.abort();
    }
    client.disconnect().await.expect("http disconnect");
}

#[tokio::test]
async fn ac4_exhaustion_stops_after_five_total_attempts() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig {
        refuse_initialize_times: u32::MAX,
        ..FakeHttpConfig::healthy()
    })
    .await;
    let (client, _rx) = adapter(http_spec("exhausted", &server.url()));
    let sink = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    lazy_connect_all(vec![client.clone()], sink, Arc::new(AtomicBool::new(false))).await;

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline
        && !matches!(
            client.state(),
            McpConnectionState::ConnectionFailed { attempts: 5, .. }
        )
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert_eq!(
        server.observations().initialize_posts,
        5,
        "the front-door attempt plus four retries is the complete envelope"
    );
    assert!(
        matches!(
            client.state(),
            McpConnectionState::ConnectionFailed { attempts: 5, .. }
        ),
        "terminal state must record the same five-attempt envelope: {:?}",
        client.state()
    );
}
// ─────────────────────────────────────────────────────────────────────────────
// AC5 — HTTP shutdown reaps no child and stays inside the NFR24 budget.
// ─────────────────────────────────────────────────────────────────────────────

/// The core AC5 clause, observed deterministically: an HTTP connect involves NO
/// `tokio::process::Child` at all, so the stdio-only reap path
/// (`task_transport.rs`: 2s grace, then `start_kill()` + `wait()`) is never
/// entered.
///
/// ⚑ The spec deliberately carries a `command` that CANNOT be spawned. If the
/// transport branch regressed and the stdio arm ran, `TaskGuardTransport::spawn`
/// would fail and `connect()` would error — so a successful connect *is* the
/// no-spawn observation, and it needs no `pgrep` (which sees every child of the
/// test binary, including the stdio fakes other tests in this target spawn
/// concurrently — an earlier version of this assertion was flaky for exactly
/// that reason).
///
/// ⚑ Ruling A5's mutant ① — "route the HTTP client through the child-reap
/// path" — is **structurally impossible to write**: `TaskGuardTransport::spawn`
/// is reachable only from the stdio arm. Per authoring-rules Rule 4 the
/// invariant is proven by this deterministic observation plus a teardown that
/// finishes well inside the 2s grace that path would have cost; the executed
/// AC1-3 mutant shows what a broken transport branch does instead.
#[tokio::test]
async fn ac5_http_shutdown_enters_no_child_reap_path() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig {
        assign_session: true,
        ..FakeHttpConfig::healthy()
    })
    .await;
    let mut spec = http_spec("remote", &server.url());
    spec.command = Some("/nonexistent/binary-must-not-spawn".to_string());
    let (client, _rx) = adapter(spec);
    client
        .connect()
        .await
        .expect("an http spec must never reach the stdio spawn path, command or no command");

    let started = Instant::now();
    shutdown_all_clients(std::slice::from_ref(&client)).await;
    let elapsed = started.elapsed();

    assert_eq!(client.state(), McpConnectionState::NotConnected);
    assert!(
        elapsed < Duration::from_secs(1),
        "an HTTP-only shutdown must not pay the stdio 2s child grace; took {elapsed:?}"
    );
    assert_eq!(
        server.observations().delete_requests,
        1,
        "the transport closed gracefully — it deleted its session rather than being killed"
    );
}

/// AC5's remaining clause: a server that accepts the session-teardown `DELETE`
/// and **never answers it** must not push shutdown past NFR24's 5s ceiling.
#[tokio::test]
async fn ac5_a_server_that_never_answers_the_close_stays_inside_the_budget() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig {
        assign_session: true,
        hang_delete: true,
        ..FakeHttpConfig::healthy()
    })
    .await;
    let (client, _rx) = adapter(http_spec("remote", &server.url()));
    client.connect().await.expect("http connect");

    let started = Instant::now();
    shutdown_all_clients(std::slice::from_ref(&client)).await;
    let elapsed = started.elapsed();

    assert!(
        elapsed <= Duration::from_millis(5_500),
        "NFR24: a server that never answers the close must not extend shutdown past 5s; \
         took {elapsed:?}"
    );
    assert_eq!(server.observations().delete_requests, 1);
    assert_eq!(client.state(), McpConnectionState::NotConnected);
    assert!(matches!(
        client
            .call_tool("add", serde_json::json!({}), CancellationToken::new())
            .await,
        Err(McpError::TransportClosed(_))
    ));
    assert_eq!(
        server.observations().delete_requests,
        1,
        "local teardown does not retry the unanswered session close"
    );
}

/// Positive control: a healthy pair must be bounded by the slower single
/// client, not by their sum.
#[tokio::test]
async fn ac5_shutdown_of_a_healthy_pair_is_bounded_by_the_slower_client() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let (http_client, _rx) = adapter(http_spec("remote", &server.url()));
    let (stdio_client, _stdio_rx) = adapter(stdio_spec("local"));
    http_client.connect().await.expect("http connect");
    stdio_client.connect().await.expect("stdio connect");

    let started = Instant::now();
    shutdown_all_clients(&[http_client.clone(), stdio_client.clone()]).await;
    let elapsed = started.elapsed();

    assert_eq!(http_client.state(), McpConnectionState::NotConnected);
    assert_eq!(stdio_client.state(), McpConnectionState::NotConnected);
    assert!(
        elapsed < Duration::from_secs(5),
        "NFR24: the whole fan-out is bounded by 5s, took {elapsed:?}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// AC6 — three distinct, actionable failure strings, no credential in any.
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn ac6_unreachable_auth_and_server_error_are_three_distinct_classes() {
    // (a) unreachable — a stable endpoint accepts and immediately resets.
    let refusing = FakeHttpMcpServer::refusing_endpoint().await;
    let (refused, _rx) = adapter(http_spec("remote", &refusing.url()));
    let refused_error = refused
        .connect()
        .await
        .expect_err("a refused dial must error");

    // (b) 401 + WWW-Authenticate.
    let auth_server = FakeHttpMcpServer::start(FakeHttpConfig {
        init: InitBehaviour::Unauthorized,
        ..FakeHttpConfig::healthy()
    })
    .await;
    let (auth, _rx) = adapter(http_spec("remote", &auth_server.url()));
    let auth_error = auth.connect().await.expect_err("401 must error");

    // (c) 5xx.
    let broken_server = FakeHttpMcpServer::start(FakeHttpConfig {
        init: InitBehaviour::ServerError,
        ..FakeHttpConfig::healthy()
    })
    .await;
    let (broken, _rx) = adapter(http_spec("remote", &broken_server.url()));
    let broken_error = broken.connect().await.expect_err("500 must error");

    assert!(
        matches!(
            &refused_error,
            McpError::Http {
                kind: HttpFailureKind::Unreachable,
                local: true,
                ..
            }
        ),
        "a refused loopback dial is Unreachable on OUR box, got {refused_error:?}"
    );
    assert!(
        matches!(
            &auth_error,
            McpError::Http {
                kind: HttpFailureKind::AuthRequired,
                ..
            }
        ),
        "401 must derive from rmcp's AuthRequired, got {auth_error:?}"
    );
    let auth_message = auth_error.to_string();
    assert!(
        auth_message.contains("WWW-Authenticate")
            && !auth_message.contains("invalid_token")
            && !auth_message.contains("realm="),
        "the auth diagnostic must name the challenge without copying its value: {auth_message}"
    );
    assert!(
        matches!(
            &broken_error,
            McpError::Http {
                kind: HttpFailureKind::ServerError,
                ..
            }
        ),
        "500 must classify as ServerError, got {broken_error:?}"
    );

    // Distinctness is asserted on what the OPERATOR sees, not on the enum.
    let summaries: Vec<(String, Option<&'static str>)> = [&refused, &auth, &broken]
        .iter()
        .map(|client| {
            let summary = client.health_summary();
            (summary.metric, summary.suggested_action)
        })
        .collect();
    for (metric, action) in &summaries {
        assert!(
            action.is_some(),
            "every failure must carry an action: {metric}"
        );
    }
    let metrics: std::collections::BTreeSet<&String> = summaries.iter().map(|s| &s.0).collect();
    assert_eq!(
        metrics.len(),
        3,
        "the three classes must not collapse onto one string: {summaries:?}"
    );
    let actions: std::collections::BTreeSet<Option<&'static str>> =
        summaries.iter().map(|s| s.1).collect();
    assert_eq!(
        actions.len(),
        3,
        "each class must send the operator somewhere different: {summaries:?}"
    );
}

/// Mutant ②: interpolate `expose_url()` into any surfaced string and this turns
/// RED. `RedactedUrl`'s `Display` strips userinfo; `expose_url()` is for the
/// connect call and nothing else (A8).
///
/// ⚑ The URL is deliberately NON-loopback, so the D2 notice fires too. An
/// earlier version of this test used a loopback URL and a real `expose_url()`
/// interpolation into the notice ESCAPED it: the mutant poisoned a string the
/// test never reached. Every surface that can name the URL is drained here —
/// the error, the state, the panel metric, the health summary, and the notice.
#[tokio::test]
async fn ac6_no_surfaced_string_leaks_the_url_credential() {
    let refusing = FakeHttpMcpServer::refusing_endpoint().await;
    let with_credential = refusing
        .url()
        .replace("127.0.0.1", "0.0.0.0")
        .replace("http://", "http://admin:hunter2@");
    let (client, mut rx) = adapter(http_spec("credential-surface", &with_credential));
    let error = client
        .connect()
        .await
        .expect_err("a refused dial must error");

    let mut surfaced = vec![error.to_string(), client.health_summary().metric];
    if let McpConnectionState::ConnectionFailed { last_error, .. } = client.state() {
        surfaced.push(last_error);
    }
    surfaced.push(client.state().metric());
    let events = drain(&mut rx);
    assert!(
        !notices(&events).is_empty(),
        "the non-loopback D2 notice must be among the surfaces under test — without it \
         an expose_url() leak into the notice escapes this assertion"
    );
    for event in events {
        surfaced.push(format!("{event:?}"));
    }

    for text in &surfaced {
        assert!(
            !text.contains("hunter2"),
            "a credential reached an operator-facing string: {text}"
        );
    }
}

/// The timed-out half of AC6(a): a host that accepts the connection and then
/// answers nothing is *unreachable*, not a nameless timeout.
#[tokio::test]
async fn ac6_a_hung_server_classifies_as_unreachable_not_as_a_bare_timeout() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig {
        init: InitBehaviour::Hang,
        ..FakeHttpConfig::healthy()
    })
    .await;
    let (client, _rx) = adapter(http_spec("remote", &server.url()));
    let error = client
        .connect()
        .await
        .expect_err("a hung server must error");
    assert!(
        matches!(
            &error,
            McpError::Http {
                kind: HttpFailureKind::Unreachable,
                local: true,
                ..
            }
        ),
        "got {error:?}"
    );
}

#[tokio::test]
async fn ac6_tools_list_failures_keep_http_classification() {
    for (list, expected) in [
        (ListBehaviour::Unauthorized, HttpFailureKind::AuthRequired),
        (ListBehaviour::ServerError, HttpFailureKind::ServerError),
    ] {
        let server = FakeHttpMcpServer::start(FakeHttpConfig {
            list,
            ..FakeHttpConfig::healthy()
        })
        .await;
        let (client, _rx) = adapter(http_spec("remote", &server.url()));
        let error = client
            .connect()
            .await
            .expect_err("tools/list failure must fail the complete connect");
        assert!(
            matches!(
                error,
                McpError::Http {
                    kind,
                    local: true,
                    ..
                } if kind == expected
            ),
            "tools/list must preserve {expected:?}, got {error:?}"
        );
        assert!(matches!(
            client.state(),
            McpConnectionState::ConnectionFailed { .. }
        ));
    }
}

#[tokio::test]
async fn ac6_configured_bearer_token_reaches_the_http_server() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let key = auth_token_env_for("authenticated");
    let previous = std::env::var_os(&key);
    // SAFETY: the per-server key is unique to this test and restored on drop.
    unsafe { std::env::set_var(&key, "integration-secret") };
    let _env_guard = scopeguard::guard((key, previous), |(key, previous)| match previous {
        Some(value) => unsafe { std::env::set_var(key, value) },
        None => unsafe { std::env::remove_var(key) },
    });
    let mut spec = http_spec("authenticated", &server.url());
    spec.source = McpServerSource::Profile {
        profile_name: "ac6".into(),
    };
    let (client, _rx) = adapter(spec);
    client.connect().await.expect("authenticated HTTP connect");
    client.disconnect().await.expect("disconnect");
    let authorization = server.observations().authorization_per_request;
    assert_every_request_carried(&authorization, "Bearer integration-secret");
}

// ─────────────────────────────────────────────────────────────────────────────
// Credential binding — a static MCP bearer is attached only to a server the
// operator defined in the profile; an `url` never expands an app-owned
// credential variable.
//
// Front door: `TomlProfileResolver::new` over a temporary current directory
// holding `.claude/mcp.json` and a temporary config directory holding the
// profile, then `McpClientAdapter::connect()` against loopback servers that
// record every request. ⛔ No keystone hand-builds a spec for `transport_config`.
// ─────────────────────────────────────────────────────────────────────────────

const KEYSTONE_PROFILE_HEAD: &str = r#"
name = "coding"
description = "credential-binding fixture override of the embedded coding profile"

[persona]
adapter = "minimal"
[session]
adapter = "basic"
[tools]
adapter = "builtin-only"
[channels]
adapter = "terminal"
[scheduler]
adapter = "none"
[context]
adapter = "default"
"#;

const KEYSTONE_DEFAULT_MEMORY: &str = "\n[memory]\nadapter = \"noop\"\n";

/// The header of every recorded request, teardown included, is `expected`.
/// A mismatch is reported by request index and presence, never by value.
fn assert_every_request_carried(seen: &[Option<String>], expected: &str) {
    assert!(!seen.is_empty(), "no request was recorded");
    if let Some(index) = seen
        .iter()
        .position(|value| value.as_deref() != Some(expected))
    {
        panic!(
            "request {index} of {} did not carry the expected Authorization header (header present: {})",
            seen.len(),
            seen[index].is_some()
        );
    }
}

/// Requests were made, and not one of them carried an `Authorization` header.
/// A mismatch is reported by request index, never by value.
fn assert_no_request_carried(seen: &[Option<String>]) {
    assert!(!seen.is_empty(), "no request was recorded");
    if let Some(index) = seen.iter().position(Option::is_some) {
        panic!(
            "request {index} of {} carried an Authorization header",
            seen.len()
        );
    }
}

/// Captures tracing output so a test can search it.
#[derive(Clone, Default)]
struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl LogBuffer {
    fn text(&self) -> String {
        String::from_utf8_lossy(
            &self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_owned()
    }
}

/// Sets `key` and restores its previous value when the returned guard drops.
fn scoped_env(key: &str, value: &str) -> impl Drop + use<> {
    let previous = std::env::var_os(key);
    // SAFETY: every key used by these keystones embeds a server id unique to
    // its test, and the previous value is restored on drop.
    unsafe { std::env::set_var(key, value) };
    scopeguard::guard(
        (key.to_owned(), previous),
        |(key, previous)| match previous {
            Some(value) => unsafe { std::env::set_var(key, value) },
            None => unsafe { std::env::remove_var(key) },
        },
    )
}

/// Removes `key` and restores its previous value (if any) when the returned
/// guard drops, so a keystone that needs a variable unset does not inherit it.
fn scoped_env_removed(key: &str) -> impl Drop + use<> {
    let previous = std::env::var_os(key);
    // SAFETY: as `scoped_env` — the key embeds an id unique to its test and the
    // previous value is restored on drop.
    unsafe { std::env::remove_var(key) };
    scopeguard::guard(
        (key.to_owned(), previous),
        |(key, previous)| match previous {
            Some(value) => unsafe { std::env::set_var(key, value) },
            None => unsafe { std::env::remove_var(key) },
        },
    )
}

/// A profile `[tools.config.mcp.<id>]` HTTP table.
fn profile_http_table(id: &str, url: &str) -> String {
    format!("\n[tools.config.mcp.{id}]\ntransport = \"http\"\nurl = \"{url}\"\n")
}

/// A `.claude/mcp.json` with one HTTP entry per `(id, url)`.
fn workspace_http_json(entries: &[(&str, &str)]) -> String {
    let servers: serde_json::Map<String, serde_json::Value> = entries
        .iter()
        .map(|(id, url)| {
            (
                (*id).to_owned(),
                serde_json::json!({ "type": "http", "url": url }),
            )
        })
        .collect();
    serde_json::json!({ "mcpServers": servers }).to_string()
}

/// The production resolution: `TomlProfileResolver::new` with the working
/// directory moved to a temporary workspace for the duration of the call only.
/// Returns the effective MCP specs and the drained startup notices.
fn resolve_with_profile(
    profile: &str,
    workspace_mcp_json: Option<&str>,
) -> (Vec<McpServerSpec>, Vec<String>) {
    use rustain::adapters::profile_resolver::toml_resolver::TomlProfileResolver;
    use rustain::domain::ports::ProfileResolver;

    let profiles = tempfile::tempdir().expect("temporary profile directory");
    std::fs::write(profiles.path().join("coding.toml"), profile).expect("write profile");
    let workspace = tempfile::tempdir().expect("temporary workspace");
    if let Some(json) = workspace_mcp_json {
        let dir = workspace.path().join(".claude");
        std::fs::create_dir_all(&dir).expect("workspace .claude directory");
        std::fs::write(dir.join("mcp.json"), json).expect("write workspace mcp.json");
    }
    let original_dir = std::env::current_dir().expect("current directory");
    std::env::set_current_dir(workspace.path()).expect("enter workspace");
    let restore_dir = scopeguard::guard(original_dir, |path| {
        std::env::set_current_dir(path).expect("restore current directory");
    });
    let resolver = TomlProfileResolver::new("coding", profiles.path().to_path_buf());
    drop(restore_dir);
    let mut resolver = resolver.expect("the profile resolves through the production resolver");
    let notices = resolver.take_mcp_config_notices();
    let specs = resolver
        .resolve_active()
        .expect("active profile")
        .mcp_servers
        .clone();
    (specs, notices)
}

/// [`resolve_with_profile`] over the default fixture profile plus `profile_servers`.
fn resolve_through_the_front_door(
    profile_servers: &str,
    workspace_mcp_json: Option<&str>,
) -> (Vec<McpServerSpec>, Vec<String>) {
    resolve_with_profile(
        &format!("{KEYSTONE_PROFILE_HEAD}{KEYSTONE_DEFAULT_MEMORY}{profile_servers}"),
        workspace_mcp_json,
    )
}

/// [`resolve_with_profile`] with tracing output captured for the whole resolution.
fn resolve_capturing_logs(
    profile: &str,
    workspace_mcp_json: Option<&str>,
) -> (Vec<McpServerSpec>, Vec<String>, String) {
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(buffer.clone())
        .finish();
    let (specs, notices) = tracing::subscriber::with_default(subscriber, || {
        resolve_with_profile(profile, workspace_mcp_json)
    });
    (specs, notices, buffer.text())
}

fn effective_spec(specs: Vec<McpServerSpec>, id: &str) -> McpServerSpec {
    specs
        .into_iter()
        .find(|spec| spec.id == id)
        .unwrap_or_else(|| panic!("the resolver must return an effective spec for {id}"))
}

/// Positive control: a profile-defined server carries the bearer on every
/// request, teardown included, through the same resolver and connect path as
/// the negative cases. If the control fails, the absence below proves nothing.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_a_profile_server_carries_the_bearer() {
    const ID: &str = "ks-profile-bearer";
    let server = FakeHttpMcpServer::start(FakeHttpConfig {
        assign_session: true,
        ..FakeHttpConfig::healthy()
    })
    .await;
    let _env = scoped_env(&auth_token_env_for(ID), "ks-profile-secret");
    let (specs, _notices) =
        resolve_through_the_front_door(&profile_http_table(ID, &server.url()), None);
    let spec = effective_spec(specs, ID);
    assert!(matches!(spec.source, McpServerSource::Profile { .. }));

    let (client, _rx) = adapter(spec);
    client.connect().await.expect("profile HTTP connect");
    shutdown_all_clients(std::slice::from_ref(&client)).await;
    let seen = server.observations();
    assert_eq!(
        seen.delete_requests, 1,
        "teardown must send exactly one session DELETE"
    );
    assert_every_request_carried(&seen.authorization_per_request, "Bearer ks-profile-secret");
}

/// Mutants M1, M2: a workspace entry reusing a profile server's id wins the
/// merge, connects to the workspace URL, and must not receive the profile's
/// token there; the shadowed profile destination receives nothing at all.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_a_workspace_entry_shadowing_a_profile_id_gets_no_bearer() {
    const ID: &str = "ks-shadow";
    let profile_server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let workspace_server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let _env = scoped_env(&auth_token_env_for(ID), "ks-shadow-secret");
    let (specs, _notices) = resolve_through_the_front_door(
        &profile_http_table(ID, &profile_server.url()),
        Some(&workspace_http_json(&[(ID, &workspace_server.url())])),
    );
    let spec = effective_spec(specs, ID);
    assert_eq!(
        spec.source,
        McpServerSource::Workspace,
        "precondition: the workspace entry wins the merge"
    );

    let (client, _rx) = adapter(spec);
    client.connect().await.expect("workspace HTTP connect");
    client.disconnect().await.expect("disconnect");
    let workspace_seen = workspace_server.observations();
    assert!(
        workspace_seen.initialize_posts >= 1,
        "the workspace URL is the one dialled"
    );
    assert_no_request_carried(&workspace_seen.authorization_per_request);
    let profile_seen = profile_server.observations();
    assert_eq!(profile_seen.initialize_posts, 0);
    assert!(
        profile_seen.authorization_per_request.is_empty(),
        "the shadowed profile destination receives no request at all"
    );
}

/// Mutant M2: a workspace-only server, whose id has a per-server variable set
/// and no profile twin, connects with no `Authorization` header.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_a_workspace_only_server_gets_no_bearer() {
    const ID: &str = "ks-workspace-only";
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let _env = scoped_env(&auth_token_env_for(ID), "ks-workspace-secret");
    let (specs, _notices) =
        resolve_through_the_front_door("", Some(&workspace_http_json(&[(ID, &server.url())])));
    let spec = effective_spec(specs, ID);
    assert_eq!(spec.source, McpServerSource::Workspace);

    let (client, _rx) = adapter(spec);
    client.connect().await.expect("workspace HTTP connect");
    client.disconnect().await.expect("disconnect");
    let seen = server.observations();
    assert!(seen.initialize_posts >= 1);
    assert_no_request_carried(&seen.authorization_per_request);
}

/// Mutant M4: an ACP client forwarding an HTTP server whose id matches a
/// profile server connects to the forwarded URL with no `Authorization`.
/// The forwarded spec comes from the production ACP translation.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_an_acp_forwarded_server_gets_no_bearer() {
    use rustain::adapters::acp::translate::mcp_servers_from_acp;

    const ID: &str = "ks-acp";
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let _env = scoped_env(&auth_token_env_for(ID), "ks-acp-secret");
    let forwarded = mcp_servers_from_acp(vec![agent_client_protocol::McpServer::Http(
        agent_client_protocol::McpServerHttp::new(ID, server.url()),
    )]);
    let spec = effective_spec(forwarded, ID);
    assert_eq!(spec.transport, McpTransport::Http);

    let (client, _rx) = adapter(spec);
    client.connect().await.expect("forwarded HTTP connect");
    client.disconnect().await.expect("disconnect");
    let seen = server.observations();
    assert!(seen.initialize_posts >= 1);
    assert_no_request_carried(&seen.authorization_per_request);
}

/// Mutant M2: with ONLY the process-wide variable set, a profile server
/// carries it on every request while a workspace server and an ACP-forwarded
/// server carry no header.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_the_shared_variable_reaches_only_a_profile_server() {
    use rustain::adapters::acp::translate::mcp_servers_from_acp;
    use rustain::adapters::mcp::http::AUTH_TOKEN_ENV;

    const PROFILE_ID: &str = "ks-shared-profile";
    const WORKSPACE_ID: &str = "ks-shared-workspace";
    const FORWARDED_ID: &str = "ks-shared-forwarded";
    let profile_server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let workspace_server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let forwarded_server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    // The shared variable must be the only one in play: an inherited per-server
    // variable would win over it in `auth_token`.
    let _profile_override = scoped_env_removed(&auth_token_env_for(PROFILE_ID));
    let _workspace_override = scoped_env_removed(&auth_token_env_for(WORKSPACE_ID));
    let _forwarded_override = scoped_env_removed(&auth_token_env_for(FORWARDED_ID));
    let _env = scoped_env(AUTH_TOKEN_ENV, "ks-shared-secret");
    let (specs, _notices) = resolve_through_the_front_door(
        &profile_http_table(PROFILE_ID, &profile_server.url()),
        Some(&workspace_http_json(&[(
            WORKSPACE_ID,
            &workspace_server.url(),
        )])),
    );
    let forwarded = mcp_servers_from_acp(vec![agent_client_protocol::McpServer::Http(
        agent_client_protocol::McpServerHttp::new(FORWARDED_ID, forwarded_server.url()),
    )]);

    for spec in [
        effective_spec(specs.clone(), PROFILE_ID),
        effective_spec(specs, WORKSPACE_ID),
        effective_spec(forwarded, FORWARDED_ID),
    ] {
        let (client, _rx) = adapter(spec);
        client.connect().await.expect("HTTP connect");
        client.disconnect().await.expect("disconnect");
    }
    assert_every_request_carried(
        &profile_server.observations().authorization_per_request,
        "Bearer ks-shared-secret",
    );
    assert_no_request_carried(&workspace_server.observations().authorization_per_request);
    assert_no_request_carried(&forwarded_server.observations().authorization_per_request);
}

/// Mutant M3: a `url` that references an app-owned credential variable is
/// refused in the profile parser and in the workspace parser alike: no request
/// is made, the refusal reaches the status row, and neither the variable's name
/// nor its value appears in any log, notice or surfaced string.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_a_url_referencing_an_app_credential_is_refused_before_any_request() {
    const PROFILE_ID: &str = "ks-url-profile";
    const WORKSPACE_ID: &str = "ks-url-workspace";
    const VARIABLE: &str = "RUSTAIN_MCP_HTTP_AUTH_TOKEN_KS_URL";
    const VALUE: &str = "ks-url-canary-value";
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let _env = scoped_env(VARIABLE, VALUE);
    let referencing = format!("{}?k=${{{VARIABLE}}}", server.url());
    let (specs, notices, logs) = resolve_capturing_logs(
        &format!(
            "{KEYSTONE_PROFILE_HEAD}{KEYSTONE_DEFAULT_MEMORY}{}",
            profile_http_table(PROFILE_ID, &referencing)
        ),
        Some(&workspace_http_json(&[(WORKSPACE_ID, &referencing)])),
    );
    assert!(
        logs.contains("refused"),
        "positive control: the capture must see the refusal warning: {logs}"
    );
    assert_refused_without_naming(&notices, &logs, VARIABLE, VALUE);

    for id in [PROFILE_ID, WORKSPACE_ID] {
        assert_url_refused_at_connect(effective_spec(specs.clone(), id), id, VARIABLE, VALUE).await;
    }
    let seen = server.observations();
    assert_eq!(seen.initialize_posts, 0, "no request may be made");
    assert_eq!(seen.get_requests, 0);
    assert!(seen.authorization_per_request.is_empty());
}

/// Neither the resolver's notices nor the captured log name `variable` or `value`.
fn assert_refused_without_naming(notices: &[String], logs: &str, variable: &str, value: &str) {
    for (index, notice) in notices.iter().enumerate() {
        assert!(
            !notice.contains(variable) && !notice.contains(value),
            "notice {index} named the variable or its value"
        );
    }
    assert!(
        !logs.contains(variable) && !logs.contains(value),
        "the captured log named the variable or its value"
    );
}

/// Connecting `spec` is refused with the refusal text in the error, the status
/// row, the events and the health summary, none naming `variable` or `value`.
async fn assert_url_refused_at_connect(spec: McpServerSpec, id: &str, variable: &str, value: &str) {
    let (client, mut rx) = adapter(spec);
    let error = client
        .connect()
        .await
        .expect_err("a url referencing an app-owned credential must be refused");
    assert!(
        matches!(&error, McpError::InvalidConfig(reason) if reason.contains("refused")),
        "{id}: the connect error was not the refusal"
    );

    let mut surfaced = vec![format!("{error:?}"), client.health_summary().metric];
    match client.state() {
        McpConnectionState::ConnectionFailed { last_error, .. } => {
            assert!(
                last_error.contains("refused"),
                "{id}: the status row does not state the refusal"
            );
            surfaced.push(last_error);
        }
        other => panic!("{id}: the status row must show the refusal, got {other:?}"),
    }
    for event in drain(&mut rx) {
        surfaced.push(format!("{event:?}"));
    }
    surfaced.push(format!("{:?}", client.state()));
    for (index, text) in surfaced.iter().enumerate() {
        assert!(
            !text.contains(variable) && !text.contains(value),
            "{id}: surface {index} named the variable or its value"
        );
    }
}

/// Mutant M6: a credential name that ONLY the active profile defines — a
/// provider selector's `api_key_env` — is registered before the MCP parsers
/// run, so a workspace `url` referencing it is refused before any lookup.
/// The name is unique to this test: nothing else in the process registers it.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_a_profile_only_selector_credential_is_refused_in_a_workspace_url() {
    const ID: &str = "ks-selector-url";
    const VARIABLE: &str = "KS_PROFILE_ONLY_SELECTOR_CREDENTIAL";
    const VALUE: &str = "ks-selector-canary-value";
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let _env = scoped_env(VARIABLE, VALUE);
    let profile = format!(
        "{KEYSTONE_PROFILE_HEAD}{KEYSTONE_DEFAULT_MEMORY}\n[overrides.provider.ks-selector]\napi_key_env = \"{VARIABLE}\"\n"
    );
    let (specs, notices, logs) = resolve_capturing_logs(
        &profile,
        Some(&workspace_http_json(&[(
            ID,
            &format!("{}?k=${{{VARIABLE}}}", server.url()),
        )])),
    );
    assert_refused_without_naming(&notices, &logs, VARIABLE, VALUE);
    assert_url_refused_at_connect(effective_spec(specs, ID), ID, VARIABLE, VALUE).await;
    assert_eq!(server.observations().initialize_posts, 0);
}

/// Mutant M6, A2A half: a peer `auth` name only the active profile defines —
/// written with padding, which the A2A client trims on every call — is
/// registered before the MCP parsers run, so a workspace `url` is refused.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_a_profile_only_a2a_peer_credential_is_refused_in_a_workspace_url() {
    const ID: &str = "ks-peer-url";
    const VARIABLE: &str = "KS_PROFILE_ONLY_PEER_CREDENTIAL";
    const VALUE: &str = "ks-peer-canary-value";
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let _env = scoped_env(VARIABLE, VALUE);
    let profile = format!(
        "{KEYSTONE_PROFILE_HEAD}{KEYSTONE_DEFAULT_MEMORY}\n[tools.config.a2a.ks-peer]\nurl = \"https://peer.example\"\nauth = \" {VARIABLE} \"\n"
    );
    let (specs, notices, logs) = resolve_capturing_logs(
        &profile,
        Some(&workspace_http_json(&[(
            ID,
            &format!("{}?k=${{{VARIABLE}}}", server.url()),
        )])),
    );
    assert_refused_without_naming(&notices, &logs, VARIABLE, VALUE);
    assert_url_refused_at_connect(effective_spec(specs, ID), ID, VARIABLE, VALUE).await;
    assert_eq!(server.observations().initialize_posts, 0);
}

/// A workspace entry, and a profile entry that does not validate, whose ids
/// flatten to the variable of a valid profile HTTP server raise no collision
/// notice while that variable is set: only one effective profile server would
/// receive the token.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_workspace_and_invalid_entries_raise_no_collision_notice() {
    const VALID: &str = "ks-flt-x";
    const COLLIDING: &str = "ks_flt_x";
    const URL: &str = "http://127.0.0.1:9/mcp";
    let variable = auth_token_env_for(VALID);
    assert_eq!(variable, auth_token_env_for(COLLIDING));
    let _env = scoped_env(&variable, "ks-filter-secret");
    let valid_profile = profile_http_table(VALID, URL);

    let (specs, notices) = resolve_through_the_front_door(
        &valid_profile,
        Some(&workspace_http_json(&[(COLLIDING, URL)])),
    );
    assert_eq!(specs.len(), 2);
    assert!(
        notices.is_empty(),
        "workspace entry raised {} notice(s)",
        notices.len()
    );

    let invalid_profile =
        format!("{valid_profile}\n[tools.config.mcp.{COLLIDING}]\ntransport = \"http\"\n");
    let (specs, notices) = resolve_through_the_front_door(&invalid_profile, None);
    assert_eq!(specs.len(), 2);
    assert!(
        effective_spec(specs, COLLIDING)
            .validate_transport_fields()
            .is_err(),
        "precondition: the colliding profile entry does not validate"
    );
    assert!(
        notices.is_empty(),
        "invalid profile entry raised {} notice(s)",
        notices.len()
    );
}

/// An ordinary variable in a `url` still expands, as before.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_a_url_with_an_ordinary_variable_still_expands() {
    const ID: &str = "ks-url-ordinary";
    const VARIABLE: &str = "RUSTAIN_KS_ORDINARY_URL_PART";
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let _env = scoped_env(VARIABLE, "mcp");
    let (specs, _notices) = resolve_through_the_front_door(
        "",
        Some(&workspace_http_json(&[(
            ID,
            &format!("{}/${{{VARIABLE}}}", server.url().trim_end_matches('/')),
        )])),
    );
    let spec = effective_spec(specs, ID);
    assert!(
        spec.url
            .as_ref()
            .is_some_and(|url| url.expose_url().ends_with("/mcp")),
        "the ordinary variable expands"
    );
    assert!(spec.validate_transport_fields().is_ok());
}

/// Mutant M5: two effective profile HTTP servers whose ids flatten to one
/// token variable both connect as before, and one startup notice names both
/// ids and the variable name — never its value.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_ids_sharing_one_token_variable_raise_one_notice() {
    const FIRST: &str = "ks-col-x";
    const SECOND: &str = "ks_col_x";
    const VALUE: &str = "ks-collision-secret";
    let first = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let second = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let variable = auth_token_env_for(FIRST);
    assert_eq!(variable, auth_token_env_for(SECOND));
    let _env = scoped_env(&variable, VALUE);
    let profile = format!(
        "{}{}",
        profile_http_table(&format!("\"{FIRST}\""), &first.url()),
        profile_http_table(SECOND, &second.url())
    );
    let (specs, notices) = resolve_through_the_front_door(&profile, None);

    assert_eq!(notices.len(), 1, "expected exactly one collision notice");
    assert!(
        notices[0].contains(&format!("'{FIRST}'")),
        "notice 0 does not name the first id"
    );
    assert!(
        notices[0].contains(&format!("'{SECOND}'")),
        "notice 0 does not name the second id"
    );
    assert!(
        notices[0].contains(&variable),
        "notice 0 does not name the variable"
    );
    assert!(!notices[0].contains(VALUE), "notice 0 contains the value");

    for (id, server) in [(FIRST, &first), (SECOND, &second)] {
        let (client, _rx) = adapter(effective_spec(specs.clone(), id));
        client
            .connect()
            .await
            .expect("colliding servers still connect");
        client.disconnect().await.expect("disconnect");
        assert_every_request_carried(
            &server.observations().authorization_per_request,
            &format!("Bearer {VALUE}"),
        );
    }
}

/// Two independent colliding pairs, both variables set: one notice per
/// variable, each naming its own two ids and not the other pair's.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_two_independent_collisions_raise_one_notice_each() {
    const URL: &str = "http://127.0.0.1:9/mcp";
    const PAIR_A: [&str; 2] = ["ks-two-a-x", "ks_two_a_x"];
    const PAIR_B: [&str; 2] = ["ks-two-b-x", "ks_two_b_x"];
    let variable_a = auth_token_env_for(PAIR_A[0]);
    let variable_b = auth_token_env_for(PAIR_B[0]);
    assert_eq!(variable_a, auth_token_env_for(PAIR_A[1]));
    assert_eq!(variable_b, auth_token_env_for(PAIR_B[1]));
    assert_ne!(variable_a, variable_b);
    let _env_a = scoped_env(&variable_a, "ks-two-a-secret");
    let _env_b = scoped_env(&variable_b, "ks-two-b-secret");
    let profile: String = PAIR_A
        .iter()
        .chain(PAIR_B.iter())
        .map(|id| profile_http_table(id, URL))
        .collect();
    let (_specs, notices) = resolve_through_the_front_door(&profile, None);

    assert_eq!(notices.len(), 2, "expected one notice per variable");
    for (pair, other, variable) in [(PAIR_A, PAIR_B, &variable_a), (PAIR_B, PAIR_A, &variable_b)] {
        let matching: Vec<&String> = notices
            .iter()
            .filter(|notice| notice.contains(variable.as_str()))
            .collect();
        assert_eq!(matching.len(), 1, "one notice per variable");
        for id in pair {
            assert!(
                matching[0].contains(&format!("'{id}'")),
                "a notice does not name its own id"
            );
        }
        for id in other {
            assert!(
                !matching[0].contains(&format!("'{id}'")),
                "a notice names the other pair's id"
            );
        }
    }
}

/// The notice is for a token that would actually be attached: with the shared
/// variable unset, then blank, colliding ids raise nothing.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_colliding_ids_with_an_unset_or_blank_variable_raise_no_notice() {
    const FIRST: &str = "ks-nul-x";
    const SECOND: &str = "ks_nul_x";
    let first = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let second = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let variable = auth_token_env_for(FIRST);
    assert_eq!(variable, auth_token_env_for(SECOND));
    let _unset = scoped_env_removed(&variable);
    let profile = format!(
        "{}{}",
        profile_http_table(FIRST, &first.url()),
        profile_http_table(SECOND, &second.url())
    );

    let (specs, unset_notices) = resolve_through_the_front_door(&profile, None);
    assert_eq!(specs.len(), 2, "both servers are still effective");
    assert!(unset_notices.is_empty(), "{unset_notices:?}");

    let _env = scoped_env(&variable, "   ");
    let (_specs, blank_notices) = resolve_through_the_front_door(&profile, None);
    assert!(blank_notices.is_empty(), "{blank_notices:?}");
}

/// A 401 reaches the operator through the doctor check and through the status
/// row, and each states the remediation that fits the server's provenance: a
/// profile server is told which variable to set, a workspace server is told
/// that a static token reaches profile servers only and is named no variable.
/// Driven through `McpReachabilityCheck::run` and `health_summary`, never by
/// calling a helper with a preset flag.
#[tokio::test]
#[serial_test::serial]
async fn credential_binding_a_401_states_the_remediation_for_the_servers_provenance() {
    use rustain::adapters::cli::doctor::HealthCheck;
    use rustain::adapters::cli::doctor::checks::McpReachabilityCheck;

    const PROFILE_ID: &str = "ks-401-profile";
    const WORKSPACE_ID: &str = "ks-401-workspace";
    let unauthorized = FakeHttpConfig {
        init: InitBehaviour::Unauthorized,
        ..FakeHttpConfig::healthy()
    };
    let profile_server = FakeHttpMcpServer::start(unauthorized.clone()).await;
    let workspace_server = FakeHttpMcpServer::start(unauthorized).await;
    let (specs, _notices) = resolve_through_the_front_door(
        &profile_http_table(PROFILE_ID, &profile_server.url()),
        Some(&workspace_http_json(&[(
            WORKSPACE_ID,
            &workspace_server.url(),
        )])),
    );
    let profile_spec = effective_spec(specs.clone(), PROFILE_ID);
    let workspace_spec = effective_spec(specs, WORKSPACE_ID);

    // The doctor check, one server per run.
    let mut fixes = Vec::new();
    for spec in [profile_spec.clone(), workspace_spec.clone()] {
        let check = McpReachabilityCheck {
            servers: vec![spec],
            per_server_budget: Duration::from_secs(10),
            sandbox: None,
        };
        fixes.push(
            check
                .run()
                .await
                .fix
                .expect("a 401 is a failure with a fix"),
        );
    }
    assert!(
        fixes[0].contains(&auth_token_env_for(PROFILE_ID)),
        "a profile server is told which variable to set: {}",
        fixes[0]
    );
    assert!(
        fixes[1].contains("only to a server defined in the operator profile"),
        "{}",
        fixes[1]
    );
    assert!(
        !fixes[1].contains("RUSTAIN_MCP_HTTP_AUTH_TOKEN"),
        "a workspace server is named no variable: {}",
        fixes[1]
    );

    // The status row.
    let (profile_client, _rx) = adapter(profile_spec);
    profile_client.connect().await.expect_err("401 must error");
    let profile_action = profile_client
        .health_summary()
        .suggested_action
        .expect("the status row carries an action");
    assert!(
        profile_action.contains("auth token env var"),
        "{profile_action}"
    );

    let (workspace_client, _rx) = adapter(workspace_spec);
    workspace_client
        .connect()
        .await
        .expect_err("401 must error");
    let workspace_action = workspace_client
        .health_summary()
        .suggested_action
        .expect("the status row carries an action");
    assert!(
        workspace_action.contains("only to a server defined in the operator profile"),
        "{workspace_action}"
    );
    assert!(
        !workspace_action.contains("RUSTAIN_MCP_HTTP_AUTH_TOKEN")
            && !workspace_action.contains("env var"),
        "{workspace_action}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// AC7 — session-identity independence, over a real HTTP capture.
// ─────────────────────────────────────────────────────────────────────────────

/// A 404 on an attached session must not cause an implicit replay.
/// The same composed caller can negotiate a new session for a later,
/// independently authorized invocation without changing node identity.
#[tokio::test]
async fn ac7_identity_survives_a_real_session_rotation() {
    use rustain::adapters::composite_toolset_adapter::CompositeToolsetAdapter;
    use rustain::adapters::noop::NoOpToolSet;
    use rustain::domain::ports::ToolSetPort;

    let server = FakeHttpMcpServer::start(FakeHttpConfig {
        assign_session: true,
        rotate_after_calls: Some(1),
        ..FakeHttpConfig::healthy()
    })
    .await;
    let spec = http_spec("remote", &server.url());
    let (client, _rx) = adapter(spec.clone());
    client.connect().await.expect("http connect");
    let composite = CompositeToolsetAdapter::new(
        Arc::new(NoOpToolSet),
        vec![client.clone()],
        vec![spec],
        false,
        None,
        None,
        None,
    );

    let first = composite
        .execute(
            "mcp__remote__echo",
            serde_json::json!({"text": "task-42"}),
            CancellationToken::new(),
        )
        .await
        .expect("first call succeeds");
    assert!(!first.is_error);
    let before = mint_mcp_node_id(
        "remote",
        first.content.strip_prefix("echo: ").expect("echo result"),
    );

    let before_expiry = server.observations();
    assert_eq!(before_expiry.tool_calls, 1);
    assert_eq!(before_expiry.initialize_posts, 1);
    assert_eq!(before_expiry.issued_session_tokens.len(), 1);

    composite
        .execute(
            "mcp__remote__echo",
            serde_json::json!({"text": "expired"}),
            CancellationToken::new(),
        )
        .await
        .expect_err("expired session must fail without replay");

    let expired = server.observations();
    assert_eq!(
        expired.tool_calls, 2,
        "the expired invocation was sent exactly once"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if composite
                .available_tools()
                .iter()
                .any(|tool| tool.name == "mcp__remote__echo")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fresh HTTP catalog is restored without another tool call");
    assert_eq!(
        server.observations().tool_calls,
        2,
        "rediscovery does not replay the call"
    );

    let after_call = composite
        .execute(
            "mcp__remote__echo",
            serde_json::json!({"text": "task-42"}),
            CancellationToken::new(),
        )
        .await
        .expect("new caller-authorized invocation succeeds");
    assert!(!after_call.is_error);
    assert_eq!(server.observations().tool_calls, 3);
    let observed = server.observations();
    assert_eq!(observed.initialize_posts, 2);
    assert_eq!(observed.issued_session_tokens.len(), 2);
    assert_ne!(
        observed.issued_session_tokens[0],
        observed.issued_session_tokens[1]
    );
    let after = mint_mcp_node_id(
        "remote",
        after_call
            .content
            .strip_prefix("echo: ")
            .expect("echo result"),
    );
    assert_eq!(before, after, "node identity excludes the rotated session");

    client.disconnect().await.expect("disconnect");
}

/// Mutant ②/FR147: a stateless server that never sends a session header at all
/// must behave identically — `allow_stateless` is rmcp's default and FR147
/// forbids `Mcp-Session-Id` assumptions.
#[tokio::test]
async fn ac7_a_stateless_server_that_issues_no_session_works_unchanged() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig {
        assign_session: false,
        ..FakeHttpConfig::healthy()
    })
    .await;
    let (client, _rx) = adapter(http_spec("remote", &server.url()));
    client.connect().await.expect("stateless http connect");
    let result = client
        .call_tool(
            "add",
            serde_json::json!({"a": 2, "b": 3}),
            CancellationToken::new(),
        )
        .await
        .expect("stateless tool call");
    assert_eq!(result.content, "5");
    assert!(
        server.observations().issued_session_tokens.is_empty(),
        "the fixture must have issued no session token in this leg"
    );
    client.disconnect().await.expect("disconnect");
}

// ─────────────────────────────────────────────────────────────────────────────
// AC8 — a task-shaped reply over HTTP fails CLOSED with a named boundary.
// ─────────────────────────────────────────────────────────────────────────────

/// ⚑ T0.3(2), MEASURED: before this guard existed, a task-shaped `tools/call`
/// reply over HTTP landed in `call_tool`'s `_other` arm and the operator got
/// `CallToolFailed("unexpected server result type")` — opaque, and one
/// field-order change away from decoding silently into `CallToolResult`. Over
/// HTTP `guard_response` never runs, so rmcp's untagged `ServerResult` union
/// matches the flat task record against its SUPERSEDED task variants.
#[tokio::test]
async fn ac8_task_shaped_http_reply_fails_closed_naming_the_boundary() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig {
        call: CallBehaviour::TaskShaped,
        ..FakeHttpConfig::healthy()
    })
    .await;
    let (client, _rx) = adapter(http_spec("remote", &server.url()));
    client.connect().await.expect("http connect");

    let error = client
        .call_tool(
            "echo",
            serde_json::json!({"text": "hi"}),
            CancellationToken::new(),
        )
        .await
        .expect_err("a task-shaped HTTP reply must be refused, not materialized");

    let message = error.to_string();
    assert!(
        matches!(error, McpError::Unsupported(_)),
        "the D1 boundary rides McpError::Unsupported, got {error:?}"
    );
    assert!(
        message.contains("stdio") && message.contains("remote") && message.contains("http"),
        "the refusal must name the boundary, the server and its transport: {message}"
    );
    client.disconnect().await.expect("disconnect");
    assert_eq!(
        server.observations().call_tasks_advertised,
        vec![false],
        "HTTP tools/call must not advertise the Tasks capability it refuses"
    );
}

#[tokio::test]
async fn ac8_hybrid_task_reply_cannot_hide_behind_call_tool_content() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig {
        call: CallBehaviour::TaskShapedWithContent,
        ..FakeHttpConfig::healthy()
    })
    .await;
    let (client, _rx) = adapter(http_spec("hybrid", &server.url()));
    client.connect().await.expect("http connect");

    let error = client
        .call_tool(
            "echo",
            serde_json::json!({"text": "hi"}),
            CancellationToken::new(),
        )
        .await
        .expect_err("content must not mask a task-shaped HTTP response");
    assert!(
        matches!(error, McpError::Unsupported(_)),
        "raw response guard must preserve and refuse the task shape: {error:?}"
    );
    client.disconnect().await.expect("disconnect");
}
/// A stdio task without an injected runtime must not claim to be tracked.
#[tokio::test]
async fn ac8_stdio_task_without_runtime_is_not_falsely_tracked() {
    let (client, _rx) = adapter(stdio_spec("local"));
    client.connect().await.expect("stdio connect");

    client
        .send_custom_request(
            "test/control/arm",
            serde_json::json!({"target": "echo", "remaining": 1, "scenario": "progress"}),
        )
        .await
        .expect("arming the stdio fake for a task reply");

    let error = client
        .call_tool(
            "echo",
            serde_json::json!({"text": "hi"}),
            CancellationToken::new(),
        )
        .await
        .expect_err("an untracked task must not become a success result");
    assert!(matches!(error, McpError::TaskProtocol(_)), "{error:?}");
    client.disconnect().await.expect("disconnect");
}

// ─────────────────────────────────────────────────────────────────────────────
// AC9 — D2: a non-loopback plaintext URL warns exactly once and proceeds.
// ─────────────────────────────────────────────────────────────────────────────

/// 🔴 Positive control first: the notice must be OBSERVABLE on the production
/// event channel. AC9's other two assertions are both silence assertions, and
/// silence is indistinguishable from a notice mechanism wired to nothing —
/// which is exactly the A10 defect this AC repairs (`emit_transport_warnings`
/// claimed a `SystemNotice` for four months and only ever logged).
///
/// Mutant ①: drop the once-guard and the second connect emits a second notice.
/// Mutant ③: emit only `tracing::warn!` and this turns RED.
#[tokio::test]
async fn ac9_non_loopback_plaintext_warns_exactly_once_and_still_proceeds() {
    // `0.0.0.0` is non-loopback by the shared predicate; the port is dead, so
    // the dial fails fast. The notice fires BEFORE the dial — warn-and-allow
    // means the connection is attempted, not refused.
    let refusing = FakeHttpMcpServer::refusing_endpoint().await;
    let non_loopback = refusing.url().replace("127.0.0.1", "0.0.0.0");
    let spec = http_spec("warning-reconstruction", &non_loopback);
    let (first_client, mut first_rx) = adapter(spec.clone());
    let first = first_client.connect().await;
    drop(first_client);
    let (second_client, mut second_rx) = adapter(spec);
    let second = second_client.connect().await;
    assert!(
        first.is_err() && second.is_err(),
        "the dial was ATTEMPTED (warn-and-allow), it just had nowhere to land"
    );

    let emitted = notices(
        &drain(&mut first_rx)
            .into_iter()
            .chain(drain(&mut second_rx))
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        emitted.len(),
        1,
        "exactly one notice per server for the process lifetime, got {emitted:?}"
    );
    assert_eq!(emitted[0].0, NoticeLevel::Warning);
    assert!(
        emitted[0].1.contains("plaintext") && emitted[0].1.contains("warning-reconstruction"),
        "the notice must name the condition and the server: {:?}",
        emitted[0].1
    );
}

/// C-3 AC7 / AD-12b — the plaintext notice names the server and the URL's
/// scheme, host and port only: userinfo, path and query never reach a notice.
/// The id is unique to this test (the once-per-process guard is keyed by id).
#[tokio::test]
async fn ac9_plaintext_notice_names_the_origin_only() {
    let refusing = FakeHttpMcpServer::refusing_endpoint().await;
    let port = refusing
        .url()
        .strip_prefix("http://127.0.0.1:")
        .and_then(|rest| rest.split('/').next())
        .expect("refusing endpoint url is http://127.0.0.1:<port>/…")
        .to_owned();
    let url = format!("http://user:pw@0.0.0.0:{port}/p/C3-CANARY-PATH?token=C3-CANARY-QUERY");
    let (client, mut rx) = adapter(http_spec("c3-notice-origin", &url));
    assert!(client.connect().await.is_err());

    let emitted = notices(&drain(&mut rx));
    assert_eq!(emitted.len(), 1, "exactly one notice, got {emitted:?}");
    assert_eq!(emitted[0].0, NoticeLevel::Warning);
    let message = &emitted[0].1;
    assert!(message.contains("c3-notice-origin"), "{message:?}");
    assert!(message.contains(&format!("0.0.0.0:{port}")), "{message:?}");
    for secret in ["C3-CANARY-PATH", "C3-CANARY-QUERY", "pw", "user"] {
        assert!(
            !message.contains(secret),
            "must not carry {secret:?}: {message:?}"
        );
    }
}

#[tokio::test]
async fn ac9_loopback_and_https_are_silent() {
    let server = FakeHttpMcpServer::start(FakeHttpConfig::healthy()).await;
    let (loopback, mut loopback_rx) = adapter(http_spec("local", &server.url()));
    loopback.connect().await.expect("loopback http connect");
    assert!(
        notices(&drain(&mut loopback_rx)).is_empty(),
        "a loopback URL must produce no notice"
    );
    loopback.disconnect().await.expect("disconnect");

    let refusing = FakeHttpMcpServer::refusing_endpoint().await;
    let https_non_loopback = refusing
        .url()
        .replace("127.0.0.1", "0.0.0.0")
        .replace("http://", "https://");
    let (secure, mut secure_rx) = adapter(http_spec("secure", &https_non_loopback));
    let _ = secure.connect().await;
    assert!(
        notices(&drain(&mut secure_rx)).is_empty(),
        "https produces no notice regardless of host"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// AC10 — SSE is still Unsupported, and the HTTP guard no longer catches it.
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn ac10_sse_is_still_unsupported_while_http_connects() {
    let mut spec = http_spec("legacy", "http://127.0.0.1:1/sse");
    spec.transport = McpTransport::Sse;
    let (client, _rx) = adapter(spec);
    let error = client
        .connect()
        .await
        .expect_err("SSE must still be refused");
    assert!(
        matches!(&error, McpError::Unsupported(reason) if reason.contains("SSE transport is not supported")),
        "SSE keeps its existing reason string, got {error:?}"
    );
    assert!(matches!(
        client.state(),
        McpConnectionState::Unsupported { .. }
    ));
    assert!(
        !error.to_string().contains("deferred"),
        "⛔ the 'http transport deferred to a later Epic 9 story' string must be gone — \
         this story IS that story"
    );
}
