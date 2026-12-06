//! Discovery-first and legacy fallback through the composed toolset and real rmcp peers.
#![cfg(feature = "test-fake-mcp")]

use rustain::adapters::{
    composite_toolset_adapter::CompositeToolsetAdapter, mcp::client::McpClientAdapter,
    noop::NoOpToolSet,
};
use rustain::domain::{
    events::AppEvent,
    models::{McpServerSource, McpServerSpec, McpTransport},
    ports::ToolSetPort,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

const VERSION: &str = "2026-07-28";
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_INFO: &str = "io.modelcontextprotocol/clientInfo";
const META_CAPS: &str = "io.modelcontextprotocol/clientCapabilities";

fn parse_capture(text: &str) -> Vec<Value> {
    text.lines()
        .enumerate()
        .map(|(index, line)| {
            serde_json::from_str(line).unwrap_or_else(|error| {
                panic!("invalid fixture capture record {}: {error}", index + 1)
            })
        })
        .collect()
}

#[tokio::test]
async fn modern_subscription_refreshes_composed_catalog_without_reconnect() {
    let dir = tempfile::tempdir().expect("fixture directory");
    let capture = dir.path().join("capture.jsonl");
    let ready = dir.path().join("subscription-ready");
    let sent = dir.path().join("subscription-sent");
    let trigger = dir.path().join("change-tools");
    let mut env = BTreeMap::new();
    env.insert("FAKE_MCP_ERA".to_owned(), "modern".to_owned());
    env.insert("FAKE_MCP_MIXED_CATALOG".to_owned(), "1".to_owned());
    env.insert(
        "FAKE_MCP_CAPTURE_FILE".to_owned(),
        capture.to_string_lossy().into_owned(),
    );
    env.insert(
        "FAKE_MCP_SUBSCRIPTION_READY_FILE".to_owned(),
        ready.to_string_lossy().into_owned(),
    );
    env.insert(
        "FAKE_MCP_SUBSCRIPTION_SENT_FILE".to_owned(),
        sent.to_string_lossy().into_owned(),
    );
    env.insert(
        "FAKE_MCP_SUBSCRIPTION_TRIGGER".to_owned(),
        trigger.to_string_lossy().into_owned(),
    );
    let spec = McpServerSpec {
        id: "refresh".into(),
        transport: McpTransport::Stdio,
        command: Some(
            crate::common::fake_mcp_binary()
                .to_string_lossy()
                .into_owned(),
        ),
        args: vec![],
        env,
        url: None,
        persistent: false,
        source: McpServerSource::Workspace,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
    let client = Arc::new(McpClientAdapter::new(spec.clone(), Some(tx)));
    client.set_self_weak(Arc::downgrade(&client));
    let composite = CompositeToolsetAdapter::new(
        Arc::new(NoOpToolSet),
        vec![client],
        vec![spec],
        true,
        None,
        None,
        None,
    );
    composite.start_mcp_connections();
    assert!(
        composite
            .mcp_initial_connect_settled(Duration::from_secs(12))
            .await
    );
    assert!(
        composite
            .available_tools()
            .iter()
            .any(|tool| tool.name == "mcp__refresh__echo")
    );
    assert!(
        !composite
            .available_tools()
            .iter()
            .any(|tool| tool.name == "mcp__refresh__group__read")
    );
    assert!(
        !composite
            .available_tools()
            .iter()
            .any(|tool| tool.name == "mcp__refresh__new_tool")
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("SDK subscription acknowledged");
    std::fs::write(trigger, b"change").expect("trigger catalog change");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if composite
                .available_tools()
                .iter()
                .any(|tool| tool.name == "mcp__refresh__new_tool")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("subscription refreshes visible catalog");
    let refreshed_tools = composite.available_tools();
    assert!(
        refreshed_tools
            .iter()
            .any(|tool| tool.name == "mcp__refresh__echo")
    );
    assert!(
        !refreshed_tools
            .iter()
            .any(|tool| tool.name == "mcp__refresh__group__read")
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !sent.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fixture recorded sent subscription notification");
    let result = composite
        .execute(
            "mcp__refresh__new_tool",
            json!({"text": "refreshed"}),
            CancellationToken::new(),
        )
        .await
        .expect("invoke added tool");
    assert!(!result.is_error);
    assert_eq!(result.content, "new: refreshed");
    composite.stop_mcp_connections().await;

    let records = parse_capture(&std::fs::read_to_string(capture).expect("read fixture capture"));
    assert_eq!(
        records
            .iter()
            .filter(|row| row["kind"] == "process")
            .count(),
        1,
        "the catalog refresh must not spawn another peer"
    );
    let methods: Vec<&str> = records
        .iter()
        .filter(|row| row["kind"] == "request")
        .filter_map(|row| row["method"].as_str())
        .collect();
    assert_eq!(
        methods
            .iter()
            .filter(|method| **method == "server/discover")
            .count(),
        1,
        "{methods:?}"
    );
    assert_eq!(
        methods
            .iter()
            .filter(|method| **method == "subscriptions/listen")
            .count(),
        1,
        "{methods:?}"
    );
    assert!(!methods.contains(&"initialize"), "{methods:?}");
    assert!(
        methods
            .iter()
            .filter(|method| **method == "tools/list")
            .count()
            >= 2,
        "{methods:?}"
    );
    assert!(methods.contains(&"tools/call"), "{methods:?}");
    let subscription = records
        .iter()
        .find(|row| row["kind"] == "subscription")
        .expect("established subscription");
    assert_eq!(subscription["requested"]["toolsListChanged"], true);
    assert_eq!(subscription["accepted"]["toolsListChanged"], true);
    assert!(
        records
            .iter()
            .any(|row| row["kind"] == "subscription_notification"
                && row["method"] == "notifications/tools/list_changed")
    );
}

async fn matrix_cell(http: bool, era: &str, rejection: Option<&str>) {
    let dir = tempfile::tempdir().expect("fixture directory");
    let capture = dir.path().join("capture.jsonl");
    let ready = dir.path().join("ready");
    let mut env = BTreeMap::new();
    env.insert("FAKE_MCP_ERA".to_owned(), era.to_owned());
    env.insert(
        "FAKE_MCP_CAPTURE_FILE".to_owned(),
        capture.to_string_lossy().into_owned(),
    );
    if let Some(mode) = rejection {
        env.insert(
            "FAKE_MCP_HTTP_DISCOVER_REJECTION".to_owned(),
            mode.to_owned(),
        );
    }
    let mut http_child = if http {
        let child = tokio::process::Command::new(crate::common::fake_mcp_binary())
            .envs(&env)
            .env("FAKE_MCP_HTTP_READY_FILE", &ready)
            .kill_on_drop(true)
            .spawn()
            .expect("start loopback peer");
        Some(child)
    } else {
        None
    };
    let url = if http {
        let path = &ready;
        Some(
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(url) = tokio::fs::read_to_string(path).await {
                        break url;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("loopback peer ready")
            .into(),
        )
    } else {
        None
    };
    let spec = McpServerSpec {
        id: "peer".to_owned(),
        transport: if http {
            McpTransport::Http
        } else {
            McpTransport::Stdio
        },
        command: if http {
            None
        } else {
            Some(
                crate::common::fake_mcp_binary()
                    .to_string_lossy()
                    .into_owned(),
            )
        },
        args: vec![],
        env: if http { BTreeMap::new() } else { env },
        url,
        persistent: false,
        source: McpServerSource::Workspace,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
    let client = Arc::new(McpClientAdapter::new(spec.clone(), Some(tx)));
    client.set_self_weak(Arc::downgrade(&client));
    let composite = CompositeToolsetAdapter::new(
        Arc::new(NoOpToolSet),
        vec![client],
        vec![spec],
        true,
        None,
        None,
        None,
    );
    composite.start_mcp_connections();
    assert!(
        composite
            .mcp_initial_connect_settled(Duration::from_secs(12))
            .await,
        "connect did not settle"
    );
    assert!(
        composite
            .available_tools()
            .iter()
            .any(|tool| tool.name == "mcp__peer__echo"),
        "{era} {http}: echo missing"
    );
    for text in ["first-23-10", "second-23-10"] {
        let result = composite
            .execute(
                "mcp__peer__echo",
                json!({"text": text}),
                CancellationToken::new(),
            )
            .await
            .expect("composed call");
        assert!(!result.is_error);
        assert_eq!(result.content, format!("echo: {text}"));
    }
    composite.stop_mcp_connections().await;
    if let Some(child) = &mut http_child {
        let _ = child.kill().await;
    }
    let records = parse_capture(&std::fs::read_to_string(capture).expect("read fixture capture"));
    let kind = if http { "http" } else { "request" };
    let requests: Vec<&Value> = records
        .iter()
        .filter(|row| row["kind"] == kind && row["method"].is_string())
        .collect();
    let methods: Vec<&str> = requests
        .iter()
        .filter_map(|row| row["method"].as_str())
        .collect();
    assert_eq!(methods.first(), Some(&"server/discover"), "{records:?}");
    if era == "retry-modern" {
        let discovers: Vec<&Value> = requests
            .iter()
            .copied()
            .filter(|row| row["method"] == "server/discover")
            .collect();
        assert_eq!(discovers.len(), 2, "retry must be bounded: {records:?}");
        assert_ne!(discovers[0]["id"], discovers[1]["id"]);
        assert!(
            records
                .iter()
                .any(|row| row["kind"] == "response" && row["error_code"] == -32022)
        );
    }
    let list = methods
        .iter()
        .position(|method| *method == "tools/list")
        .expect("list");
    let calls: Vec<usize> = methods
        .iter()
        .enumerate()
        .filter_map(|(i, method)| (*method == "tools/call").then_some(i))
        .collect();
    assert!(
        calls.len() >= 2 && list < calls[0] && calls[0] < calls[1],
        "{methods:?}"
    );
    if era == "legacy" {
        let init = methods
            .iter()
            .position(|method| *method == "initialize")
            .expect("legacy initialize");
        assert!(init > 0 && init < list);
        assert_ne!(requests[0]["id"], requests[init]["id"]);
        assert_eq!(
            requests[init]["initialize"]["protocolVersion"],
            "2025-11-25"
        );
        assert_eq!(
            requests[init]["initialize"]["clientInfo"]["name"],
            "rustain"
        );
        assert_eq!(
            requests[init]["initialize"]["clientInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        // HTTP middleware and the stdio input tap record arrivals before SDK
        // handlers can be scheduled out of order.
        let wire_kind = if http { "http" } else { "stdio" };
        let wire_position = |method: &str| {
            records
                .iter()
                .position(|row| row["kind"] == wire_kind && row["method"] == method)
                .unwrap_or_else(|| panic!("missing {method}: {records:?}"))
        };
        let discover = wire_position("server/discover");
        let initialize = wire_position("initialize");
        let initialized = wire_position("notifications/initialized");
        let wire_list = wire_position("tools/list");
        let wire_call = wire_position("tools/call");
        let rejection = records
            .iter()
            .position(|row| {
                if http {
                    row["kind"] == "http_response"
                        && row["method"] == "server/discover"
                        && row["id"] == records[discover]["id"]
                        && (row["status"] == 400 || row["error_code"] == -32601)
                } else {
                    row["kind"] == "response"
                        && row["id"] == records[discover]["id"]
                        && row["error_code"] == -32601
                }
            })
            .unwrap_or_else(|| panic!("missing discovery rejection: {records:?}"));
        assert!(
            discover < rejection
                && rejection < initialize
                && initialize < initialized
                && initialized < wire_list
                && wire_list < wire_call,
            "{records:?}"
        );
        assert!(!records[discover]["id"].is_null() && !records[initialize]["id"].is_null());
        assert_ne!(records[discover]["id"], records[initialize]["id"]);
    } else {
        assert!(!methods.contains(&"initialize"), "{methods:?}");
        for &index in &[0, list, calls[0], calls[1]] {
            let meta = &requests[index]["meta"];
            assert_eq!(meta[META_VERSION], VERSION);
            assert_eq!(meta[META_INFO]["name"], "rustain");
            assert_eq!(meta[META_INFO]["version"], env!("CARGO_PKG_VERSION"));
            assert!(meta[META_CAPS].is_object());
            if http {
                assert_eq!(requests[index]["protocol_version"], VERSION);
                assert_eq!(requests[index]["mcp_method"], methods[index]);
                assert_eq!(requests[index]["session_present"], false);
                if methods[index] == "tools/call" {
                    assert_eq!(requests[index]["mcp_name"], "echo");
                }
            }
        }
        if http {
            assert!(
                !records.iter().any(|row| row["kind"] == "http"
                    && (row["http_method"] == "GET" || row["http_method"] == "DELETE")),
                "{records:?}"
            );
        }
    }
    if rejection.is_some() {
        assert!(
            records
                .iter()
                .any(|row| row["kind"] == "http_response" && row["status"] == 400)
        );
    }
}

#[tokio::test]
async fn real_peer_protocol_matrix() {
    for http in [false, true] {
        for era in ["modern", "dual", "legacy"] {
            matrix_cell(http, era, None).await;
        }
    }
}

#[tokio::test]
async fn compatible_unsupported_version_retries_once_then_uses_real_peer() {
    for http in [false, true] {
        matrix_cell(http, "retry-modern", None).await;
    }
}

#[tokio::test]
async fn legacy_http_plain_and_json_discovery_rejections_fall_back() {
    for rejection in ["plain", "json"] {
        matrix_cell(true, "legacy", Some(rejection)).await;
    }
}

async fn modern_rejection_does_not_fallback(http: bool, era: &str) {
    let dir = tempfile::tempdir().expect("fixture directory");
    let capture = dir.path().join("capture.jsonl");
    let ready = dir.path().join("ready");
    let mut env = BTreeMap::new();
    env.insert("FAKE_MCP_ERA".to_owned(), era.to_owned());
    env.insert(
        "FAKE_MCP_CAPTURE_FILE".to_owned(),
        capture.to_string_lossy().into_owned(),
    );
    let mut child = if http {
        Some(
            tokio::process::Command::new(crate::common::fake_mcp_binary())
                .envs(&env)
                .env("FAKE_MCP_HTTP_READY_FILE", &ready)
                .kill_on_drop(true)
                .spawn()
                .expect("start loopback peer"),
        )
    } else {
        None
    };
    let url = if http {
        Some(
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(url) = tokio::fs::read_to_string(&ready).await {
                        break url;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("loopback peer ready")
            .into(),
        )
    } else {
        None
    };
    let spec = McpServerSpec {
        id: "negative".into(),
        transport: if http {
            McpTransport::Http
        } else {
            McpTransport::Stdio
        },
        command: if http {
            None
        } else {
            Some(
                crate::common::fake_mcp_binary()
                    .to_string_lossy()
                    .into_owned(),
            )
        },
        args: vec![],
        env: if http { BTreeMap::new() } else { env },
        url,
        persistent: false,
        source: McpServerSource::Workspace,
    };
    let client = Arc::new(McpClientAdapter::new(spec, None));
    client.set_self_weak(Arc::downgrade(&client));
    assert!(client.connect().await.is_err(), "{era} must fail");
    if let Some(child) = &mut child {
        let _ = child.kill().await;
    }
    let rows = parse_capture(&std::fs::read_to_string(capture).expect("read fixture capture"));
    let kind = if http { "http" } else { "request" };
    let methods: Vec<&str> = rows
        .iter()
        .filter(|row| row["kind"] == kind)
        .filter_map(|row| row["method"].as_str())
        .collect();
    assert_eq!(methods.first(), Some(&"server/discover"), "{rows:?}");
    assert!(
        !methods.contains(&"initialize"),
        "{era} must not downgrade: {methods:?}"
    );
    if era == "no-common" {
        assert_eq!(
            methods
                .iter()
                .filter(|method| **method == "server/discover")
                .count(),
            1,
            "a disjoint offer must not retry"
        );
    }
}

#[tokio::test]
async fn modern_refusals_do_not_trigger_legacy_fallback() {
    for http in [false, true] {
        for era in ["mismatch", "missing-capability", "no-common"] {
            modern_rejection_does_not_fallback(http, era).await;
        }
    }
}

#[tokio::test]
async fn explicit_legacy_client_distinguishes_dual_and_modern_peers() {
    use rmcp::{
        ServiceExt,
        model::ClientConfig,
        transport::{
            StreamableHttpClientTransport, TokioChildProcess,
            streamable_http_client::StreamableHttpClientTransportConfig,
        },
    };
    for http in [false, true] {
        for era in ["dual", "modern"] {
            let dir = tempfile::tempdir().expect("fixture directory");
            let capture = dir.path().join("capture.jsonl");
            let ready = dir.path().join("ready");
            let mut command = tokio::process::Command::new(crate::common::fake_mcp_binary());
            command
                .env("FAKE_MCP_ERA", era)
                .env("FAKE_MCP_CAPTURE_FILE", &capture);
            let mut child = None;
            if http {
                command
                    .env("FAKE_MCP_HTTP_READY_FILE", &ready)
                    .kill_on_drop(true);
                child = Some(command.spawn().expect("start loopback peer"));
                let url = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if let Ok(url) = tokio::fs::read_to_string(&ready).await {
                            break url;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("loopback peer ready");
                let _ = rustls::crypto::ring::default_provider().install_default();
                let transport = StreamableHttpClientTransport::from_config(
                    StreamableHttpClientTransportConfig::with_uri(url),
                );
                let result = ClientConfig::default().serve(transport).await;
                if era == "dual" {
                    let client = result.expect("dual accepts initialize");
                    assert!(
                        !client
                            .list_tools(None)
                            .await
                            .expect("list")
                            .tools
                            .is_empty()
                    );
                    client.cancel().await.expect("close client");
                } else {
                    assert!(result.is_err(), "modern-only must reject initialize");
                }
            } else {
                let transport = TokioChildProcess::new(command).expect("start stdio peer");
                let result = ClientConfig::default().serve(transport).await;
                if era == "dual" {
                    let client = result.expect("dual accepts initialize");
                    assert!(
                        !client
                            .list_tools(None)
                            .await
                            .expect("list")
                            .tools
                            .is_empty()
                    );
                    client.cancel().await.expect("close client");
                } else {
                    assert!(result.is_err(), "modern-only must reject initialize");
                }
            }
            if let Some(child) = &mut child {
                let _ = child.kill().await;
            }
            let rows =
                parse_capture(&std::fs::read_to_string(capture).expect("read fixture capture"));
            let kind = if http { "http" } else { "request" };
            let methods: Vec<&str> = rows
                .iter()
                .filter(|row| row["kind"] == kind)
                .filter_map(|row| row["method"].as_str())
                .collect();
            assert_eq!(methods.first(), Some(&"initialize"), "{rows:?}");
            assert!(!methods.contains(&"server/discover"));
        }
    }
}

#[tokio::test]
async fn discovery_auth_refusal_never_falls_back_or_leaks_static_token() {
    use rustain::adapters::mcp::http::auth_token_env_for;
    let dir = tempfile::tempdir().expect("fixture directory");
    let capture = dir.path().join("capture.jsonl");
    let ready = dir.path().join("ready");
    let mut child = tokio::process::Command::new(crate::common::fake_mcp_binary())
        .env("FAKE_MCP_ERA", "modern")
        .env("FAKE_MCP_HTTP_AUTH_REFUSAL", "1")
        .env("FAKE_MCP_CAPTURE_FILE", &capture)
        .env("FAKE_MCP_HTTP_READY_FILE", &ready)
        .kill_on_drop(true)
        .spawn()
        .expect("start loopback peer");
    let url = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(url) = tokio::fs::read_to_string(&ready).await {
                break url;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("loopback peer ready");
    let key = auth_token_env_for("story-23-10-auth");
    let previous = std::env::var_os(&key);
    // This server-scoped key is unique to this test and is restored afterwards.
    unsafe { std::env::set_var(&key, "fixture-private-token-23-10") };
    let _guard = scopeguard::guard((key, previous), |(key, previous)| match previous {
        Some(value) => unsafe { std::env::set_var(key, value) },
        None => unsafe { std::env::remove_var(key) },
    });
    let spec = McpServerSpec {
        id: "story-23-10-auth".into(),
        transport: McpTransport::Http,
        command: None,
        args: vec![],
        env: BTreeMap::new(),
        url: Some(url.into()),
        persistent: false,
        source: McpServerSource::Profile {
            profile_name: "story-23-10".into(),
        },
    };
    let client = McpClientAdapter::new(spec, None);
    let error = client.connect().await.expect_err("401 must fail discovery");
    assert!(!error.to_string().contains("fixture-private-token-23-10"));
    let _ = child.kill().await;
    let text = std::fs::read_to_string(capture).expect("capture");
    assert!(!text.contains("fixture-private-token-23-10"));
    let rows = parse_capture(&text);
    let requests: Vec<&Value> = rows.iter().filter(|row| row["kind"] == "http").collect();
    assert_eq!(requests.len(), 1, "{rows:?}");
    assert_eq!(requests[0]["method"], "server/discover");
    assert_eq!(requests[0]["authorization_present"], true);
    assert!(
        rows.iter()
            .any(|row| row["kind"] == "http_response" && row["status"] == 401)
    );
}
