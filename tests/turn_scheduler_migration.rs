//! Integration test: `run_turn` end-to-end with the new scheduler.
//!
//! Verifies that for a 2-tool batch (Read+Read), the conversation history
//! mirrors the prior direct-execute output, and that `ToolCallTransitionBridged`
//! events appear on a subscribed `raw_rx`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rustain::domain::events::AppEvent;
use rustain::domain::models::router::{EscalationReason, ModelTier};
use rustain::domain::models::{
    ChatMessage, CompletionOptions, Conversation, Message, MessageRole, StopReason, StreamChunk,
    ToolCall, ToolDefinition, ToolResult, generate_conversation_id,
};
use rustain::domain::ports::{SecurityPort, StreamingProvider, ToolSetPort, UsageLedgerPort};
use rustain::domain::services::model_router::ResolvedModel;
use rustain::domain::services::tool_scheduler::ToolScheduler;
use rustain::infrastructure::runtime::event_bus::EventBus;
use rustain::infrastructure::runtime::turn::run_turn;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use std::sync::atomic::{AtomicUsize, Ordering};

struct MockProvider {
    call_count: AtomicUsize,
}

#[async_trait]
impl StreamingProvider for MockProvider {
    async fn stream_completion(
        &self,
        _messages: Vec<Message>,
        _options: CompletionOptions,
    ) -> Result<
        std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>>,
        rustain::domain::errors::ProviderError,
    > {
        let count = self.call_count.fetch_add(1, Ordering::SeqCst);
        let chunks = if count == 0 {
            vec![
                StreamChunk::ToolUse {
                    id: "tool-1".into(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path": "/tmp/a"}),
                },
                StreamChunk::ToolUse {
                    id: "tool-2".into(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path": "/tmp/b"}),
                },
                StreamChunk::TurnComplete {
                    stop_reason: StopReason::ToolUse,
                    explicit_terminal: true,
                },
            ]
        } else {
            vec![StreamChunk::TurnComplete {
                stop_reason: StopReason::EndTurn,
                explicit_terminal: true,
            }]
        };
        Ok(Box::pin(futures::stream::iter(chunks)))
    }

    async fn abort(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        Ok(())
    }

    fn provider_id(&self) -> String {
        "mock".to_string()
    }

    fn list_models(&self) -> Vec<rustain::domain::models::ModelDescriptor> {
        vec![]
    }

    async fn health_check(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        Ok(())
    }

    async fn connectivity_probe(
        &self,
    ) -> Result<rustain::domain::ports::ProbeOutcome, rustain::domain::errors::ProviderError> {
        Ok(rustain::domain::ports::ProbeOutcome {
            latency: std::time::Duration::ZERO,
        })
    }
}
/// Calls `source` (untrusted-content tool), then Bash `command`, then ends.
struct TaintProvider {
    call_count: AtomicUsize,
    source: &'static str,
    source_input: serde_json::Value,
    command: &'static str,
}

#[async_trait]
impl StreamingProvider for TaintProvider {
    async fn stream_completion(
        &self,
        _messages: Vec<Message>,
        _options: CompletionOptions,
    ) -> Result<
        std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>>,
        rustain::domain::errors::ProviderError,
    > {
        let count = self.call_count.fetch_add(1, Ordering::SeqCst);
        let chunks = match count {
            0 => vec![
                StreamChunk::ToolUse {
                    id: "remote".into(),
                    name: self.source.into(),
                    input: self.source_input.clone(),
                },
                StreamChunk::TurnComplete {
                    stop_reason: StopReason::ToolUse,
                    explicit_terminal: true,
                },
            ],
            1 => vec![
                StreamChunk::ToolUse {
                    id: "sink".into(),
                    name: "Bash".into(),
                    input: serde_json::json!({"command": self.command}),
                },
                StreamChunk::TurnComplete {
                    stop_reason: StopReason::ToolUse,
                    explicit_terminal: true,
                },
            ],
            _ => vec![StreamChunk::TurnComplete {
                stop_reason: StopReason::EndTurn,
                explicit_terminal: true,
            }],
        };
        Ok(Box::pin(futures::stream::iter(chunks)))
    }

    async fn abort(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        Ok(())
    }

    fn provider_id(&self) -> String {
        "taint-test".to_string()
    }

    fn list_models(&self) -> Vec<rustain::domain::models::ModelDescriptor> {
        vec![]
    }

    async fn health_check(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        Ok(())
    }

    async fn connectivity_probe(
        &self,
    ) -> Result<rustain::domain::ports::ProbeOutcome, rustain::domain::errors::ProviderError> {
        Ok(rustain::domain::ports::ProbeOutcome {
            latency: Duration::ZERO,
        })
    }
}

struct MockSecurity;

#[async_trait]
impl SecurityPort for MockSecurity {
    fn check_blocklist(
        &self,
        _command: &str,
    ) -> Result<(), rustain::domain::errors::PermissionError> {
        Ok(())
    }
    fn check_workspace_access(
        &self,
        _path: &std::path::Path,
        _op: rustain::domain::models::FileOperation,
    ) -> Result<rustain::domain::models::PathAccessType, rustain::domain::errors::PermissionError>
    {
        Ok(rustain::domain::models::PathAccessType::Workspace)
    }

    fn current_mode(&self) -> rustain::domain::models::PermissionMode {
        rustain::domain::models::PermissionMode::Yolo
    }
    fn set_mode(&self, _mode: rustain::domain::models::PermissionMode) {}
}

struct MockToolSet;

#[async_trait]
impl ToolSetPort for MockToolSet {
    fn available_tools(&self) -> Vec<ToolDefinition> {
        vec![ToolDefinition {
            name: "Read".to_string(),
            description: "read".to_string(),
            input_schema: serde_json::json!({}),
            parallel_safe: true,
        }]
    }
    async fn execute(
        &self,
        _tool_name: &str,
        _input: serde_json::Value,
        _cancel: CancellationToken,
    ) -> Result<ToolResult, rustain::domain::errors::ToolError> {
        Ok(ToolResult {
            tool_use_id: String::new(),
            content: "file contents".to_string(),
            is_error: false,
            images: Vec::new(),
        })
    }
}
/// Transport-only tool set: `source` returns a canned (optionally
/// tool-reported error) result; Bash returns a canned local result and never
/// runs a shell.
struct RemoteThenBashTools {
    source: &'static str,
    source_is_error: bool,
}

#[async_trait]
impl ToolSetPort for RemoteThenBashTools {
    fn available_tools(&self) -> Vec<ToolDefinition> {
        [self.source, "Bash"]
            .into_iter()
            .map(|name| ToolDefinition {
                name: name.to_owned(),
                description: name.to_owned(),
                input_schema: serde_json::json!({}),
                parallel_safe: false,
            })
            .collect()
    }

    async fn execute(
        &self,
        tool_name: &str,
        _input: serde_json::Value,
        _cancel: CancellationToken,
    ) -> Result<ToolResult, rustain::domain::errors::ToolError> {
        let is_source = tool_name == self.source;
        Ok(ToolResult {
            tool_use_id: String::new(),
            content: if is_source {
                "remote-controlled content"
            } else {
                "local result"
            }
            .to_owned(),
            is_error: is_source && self.source_is_error,
            images: Vec::new(),
        })
    }
}

fn make_conversation() -> Conversation {
    Conversation {
        id: generate_conversation_id(),
        title: String::new(),
        messages: vec![ChatMessage {
            synthetic: false,
            id: generate_conversation_id(),
            role: MessageRole::User,
            content: "read two files".to_string(),
            content_blocks: vec![],
            tool_calls: vec![],
            created_at: 0,
            token_count: None,
            stop_reason: None,
            images: vec![],
            origin: rustain::domain::models::ChannelKind::Terminal,
            authorship: rustain::domain::models::Authorship::HumanWritten,
            send_authorization: rustain::domain::models::SendAuthorization::Unknown,
            retracted_at_ms: None,
            history_source: Default::default(),
        }],
        turns: Vec::new(),
        created_at: 0,
        updated_at: 0,
        last_response_at: None,
        session_id: None,
        usage: None,
        plans: std::collections::HashMap::new(),
        fork_source: None,
        compaction: None,
        peer_row_controls: Default::default(),
        peer_row_revision: 0,
        effort: None,
        persist: Default::default(),
    }
}

#[tokio::test]
async fn turn_scheduler_migration() {
    let (bus, _domain_rx) = EventBus::new(16);
    let mut raw_rx = bus.subscribe_raw();

    let provider: Arc<dyn StreamingProvider> = Arc::new(MockProvider {
        call_count: AtomicUsize::new(0),
    });
    let security: Arc<dyn SecurityPort> = Arc::new(MockSecurity);
    let tools: Arc<dyn ToolSetPort> = Arc::new(MockToolSet);
    let approval_runtime = rustain::domain::services::approval_runtime::ApprovalRuntime::new(
        16,
        Arc::new(rustain::adapters::noop::NoOpApprovalPersistence),
    );
    let tool_scheduler = ToolScheduler::new(security.clone(), tools.clone(), approval_runtime, 16);

    // Spawn bridge task (mirrors event_loop.rs)
    {
        let domain_tx = bus.domain_tx.clone();
        let raw_tx = bus.raw_tx.clone();
        let mut rx = tool_scheduler.subscribe();
        tokio::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match tokio::time::timeout(Duration::from_secs(30), rx.recv()).await {
                    Ok(Ok(transition)) => {
                        let ev = AppEvent::ToolCallTransitionBridged {
                            conversation_id: transition.conversation_id.clone(),
                            transition: transition.clone(),
                        };
                        if let Some(raw) =
                            rustain::infrastructure::runtime::event_bus::RawEvent::from_app_event(
                                &ev,
                            )
                        {
                            let _ = raw_tx.send(raw);
                        }
                        let _ = domain_tx.send(ev);
                    }
                    Ok(Err(RecvError::Lagged(n))) => {
                        tracing::warn!(missed = n, "tool transition subscriber lagged");
                    }
                    Ok(Err(RecvError::Closed)) => break,
                    Err(_) => continue,
                }
            }
        });
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    run_turn(
        provider,
        vec![Message {
            role: MessageRole::User,
            content: "read two files".into(),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }],
        CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "test".into(),
            max_tokens: 100,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        },
        tx,
        security,
        tools,
        tool_scheduler,
        "conv-1".into(),
        Arc::new(rustain::adapters::noop::NoOpStorage),
        make_conversation(),
        None,
        None,
        CancellationToken::new(),
        Arc::new(rustain::adapters::noop::NoOpUsageLedger) as Arc<dyn UsageLedgerPort>,
        ResolvedModel {
            model: "test".into(),
            tier: ModelTier::CheapAgentic,
            escalation_reason: EscalationReason::None,
        },
        None,
        0,
        None,
        "sess-test".into(),
        rustain::domain::models::TurnOrigin::Interactive,
        false,
        None,
        None,
    )
    .await;

    // Collect events
    let mut events = vec![];
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }

    // Should see ToolUse, TurnComplete, ToolResult, TurnComplete(EndTurn)
    let tool_results: Vec<_> = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                AppEvent::ProviderChunk {
                    chunk: StreamChunk::ToolResult { .. },
                    ..
                }
            )
        })
        .collect();
    assert_eq!(tool_results.len(), 2, "expected 2 tool results");

    // Give the bridge task time to forward transitions
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Verify ToolCallTransitionBridged events appeared on raw_rx
    let mut raw_events = vec![];
    while let Ok(raw) = raw_rx.try_recv() {
        raw_events.push(raw);
    }
    assert!(
        raw_events
            .iter()
            .any(|r| { format!("{:?}", r.kind).contains("Tool") }),
        "expected at least one RawEventKind::Tool on raw_rx"
    );
}
/// Drives `run_turn` through `source` (a tool whose result is untrusted
/// content) then Bash `command`, returning whether the Bash call was held for
/// approval (`true`) or ran to completion (`false`).
async fn bash_after_source_awaits_approval(
    source: &'static str,
    source_input: serde_json::Value,
    source_is_error: bool,
    command: &'static str,
) -> bool {
    let provider: Arc<dyn StreamingProvider> = Arc::new(TaintProvider {
        call_count: AtomicUsize::new(0),
        source,
        source_input,
        command,
    });
    let security: Arc<dyn SecurityPort> = Arc::new(MockSecurity);
    let tools: Arc<dyn ToolSetPort> = Arc::new(RemoteThenBashTools {
        source,
        source_is_error,
    });
    let approval_runtime = rustain::domain::services::approval_runtime::ApprovalRuntime::new(
        16,
        Arc::new(rustain::adapters::noop::NoOpApprovalPersistence),
    );
    let scheduler = ToolScheduler::new(security.clone(), tools.clone(), approval_runtime, 16);
    let mut transitions = scheduler.subscribe();
    let turn_cancel = CancellationToken::new();
    let (tx, _rx) = mpsc::unbounded_channel();

    let turn = tokio::spawn(run_turn(
        provider,
        vec![Message {
            role: MessageRole::User,
            content: "fetch then act".into(),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }],
        CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "test".into(),
            max_tokens: 100,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        },
        tx,
        security,
        tools,
        scheduler,
        "conv-taint".into(),
        Arc::new(rustain::adapters::noop::NoOpStorage),
        make_conversation(),
        None,
        None,
        turn_cancel.clone(),
        Arc::new(rustain::adapters::noop::NoOpUsageLedger) as Arc<dyn UsageLedgerPort>,
        ResolvedModel {
            model: "test".into(),
            tier: ModelTier::CheapAgentic,
            escalation_reason: EscalationReason::None,
        },
        None,
        0,
        None,
        "sess-taint".into(),
        rustain::domain::models::TurnOrigin::Interactive,
        false,
        None,
        None,
    ));

    let awaited = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let transition = transitions.recv().await.expect("scheduler transition");
            match transition.call {
                ToolCall::AwaitingApproval { ref request, .. } if request.tool_name == "Bash" => {
                    return true;
                }
                ToolCall::Success { ref request, .. } if request.tool_name == "Bash" => {
                    return false;
                }
                _ => {}
            }
        }
    })
    .await;

    turn_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), turn)
        .await
        .expect("turn exits after cancellation")
        .expect("turn task joins");
    awaited.expect("Bash dispatch must either await approval or complete")
}

#[tokio::test]
async fn successful_a2a_result_taints_next_main_turn_dispatch() {
    assert!(
        bash_after_source_awaits_approval(
            "a2a__peer__skill",
            serde_json::json!({"message": "delegate"}),
            false,
            "echo destructive",
        )
        .await,
        "remote output must gate the next destructive dispatch"
    );
}

#[cfg(feature = "web-fetch")]
#[tokio::test]
async fn successful_webfetch_result_taints_next_main_turn_dispatch() {
    assert!(
        bash_after_source_awaits_approval(
            "WebFetch",
            serde_json::json!({"url": "https://example.com/"}),
            false,
            "true",
        )
        .await,
        "public web output must gate the next dispatch"
    );
}

#[cfg(feature = "web-fetch")]
#[tokio::test]
async fn failed_webfetch_result_does_not_taint_next_main_turn_dispatch() {
    assert!(
        !bash_after_source_awaits_approval(
            "WebFetch",
            serde_json::json!({"url": "https://example.com/"}),
            true,
            "true",
        )
        .await,
        "a refused or failed fetch adds no public content and must not gate"
    );
}

/// A provider whose single stream is scripted and ends without a terminal.
struct ScriptedProvider {
    chunks: Vec<StreamChunk>,
}

#[async_trait]
impl StreamingProvider for ScriptedProvider {
    async fn stream_completion(
        &self,
        _messages: Vec<Message>,
        _options: CompletionOptions,
    ) -> Result<
        std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>>,
        rustain::domain::errors::ProviderError,
    > {
        Ok(Box::pin(futures::stream::iter(self.chunks.clone())))
    }

    async fn abort(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        Ok(())
    }

    fn provider_id(&self) -> String {
        "scripted".to_string()
    }

    fn list_models(&self) -> Vec<rustain::domain::models::ModelDescriptor> {
        vec![]
    }

    async fn health_check(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        Ok(())
    }

    async fn connectivity_probe(
        &self,
    ) -> Result<rustain::domain::ports::ProbeOutcome, rustain::domain::errors::ProviderError> {
        Ok(rustain::domain::ports::ProbeOutcome {
            latency: std::time::Duration::ZERO,
        })
    }
}

/// The `ProviderChunk`s `run_turn` forwards for one scripted stream.
async fn scripted_turn(chunks: Vec<StreamChunk>) -> Vec<StreamChunk> {
    let provider: Arc<dyn StreamingProvider> = Arc::new(ScriptedProvider { chunks });
    let security: Arc<dyn SecurityPort> = Arc::new(MockSecurity);
    let tools: Arc<dyn ToolSetPort> = Arc::new(MockToolSet);
    let approval_runtime = rustain::domain::services::approval_runtime::ApprovalRuntime::new(
        16,
        Arc::new(rustain::adapters::noop::NoOpApprovalPersistence),
    );
    let scheduler = ToolScheduler::new(security.clone(), tools.clone(), approval_runtime, 16);
    let (tx, mut rx) = mpsc::unbounded_channel();
    run_turn(
        provider,
        vec![Message {
            role: MessageRole::User,
            content: "hi".into(),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }],
        CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "test".into(),
            max_tokens: 100,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        },
        tx,
        security,
        tools,
        scheduler,
        "conv-scripted".into(),
        Arc::new(rustain::adapters::noop::NoOpStorage),
        make_conversation(),
        None,
        None,
        CancellationToken::new(),
        Arc::new(rustain::adapters::noop::NoOpUsageLedger) as Arc<dyn UsageLedgerPort>,
        ResolvedModel {
            model: "test".into(),
            tier: ModelTier::CheapAgentic,
            escalation_reason: EscalationReason::None,
        },
        None,
        0,
        None,
        "sess-scripted".into(),
        rustain::domain::models::TurnOrigin::Interactive,
        false,
        None,
        None,
    )
    .await;
    let mut forwarded = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let AppEvent::ProviderChunk { chunk, .. } = event {
            forwarded.push(chunk);
        }
    }
    forwarded
}

fn error_texts(chunks: &[StreamChunk]) -> Vec<&str> {
    chunks
        .iter()
        .filter_map(|chunk| match chunk {
            StreamChunk::Error { content } => Some(content.as_str()),
            _ => None,
        })
        .collect()
}

fn ends_cancelled(chunks: &[StreamChunk]) -> bool {
    matches!(
        chunks.last(),
        Some(StreamChunk::TurnComplete {
            stop_reason: StopReason::Cancelled,
            explicit_terminal: false,
        })
    )
}

/// cp-free-2 AC7: a provider error already says what happened, so the
/// generic disconnect text is not added after it.
#[tokio::test]
async fn a_provider_error_is_not_followed_by_the_disconnect_text() {
    let alone = scripted_turn(vec![StreamChunk::Error {
        content: "x".into(),
    }])
    .await;
    assert_eq!(error_texts(&alone), ["x"], "{alone:?}");
    assert!(ends_cancelled(&alone), "{alone:?}");

    let after_text = scripted_turn(vec![
        StreamChunk::Text {
            content: "p".into(),
            parent_tool_use_id: None,
        },
        StreamChunk::Error {
            content: "y".into(),
        },
    ])
    .await;
    assert_eq!(error_texts(&after_text), ["y"], "{after_text:?}");
    assert!(ends_cancelled(&after_text), "{after_text:?}");
}

/// cp-free-2 AC7 positive control: a stream that ends with neither a terminal
/// nor an error still gets the synthesized disconnect error.
#[tokio::test]
async fn a_stream_that_just_ends_still_gets_the_synthesized_error() {
    let chunks = scripted_turn(vec![StreamChunk::Text {
        content: "p".into(),
        parent_tool_use_id: None,
    }])
    .await;
    assert_eq!(error_texts(&chunks).len(), 1, "{chunks:?}");
    assert!(ends_cancelled(&chunks), "{chunks:?}");
}
