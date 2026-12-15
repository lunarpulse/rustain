//! Story 23.2b (2br, review findings 2 and 3): the SHARED turn producer, which every surface
//! (TUI forwarder, ACP, daemon, ask) reads, never lets a hook-gated turn end as a success when its
//! stop check could not run or its repaired response did not end cleanly.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream;
use rustain::adapters::noop::{NoOpApprovalPersistence, NoOpSecurity, NoOpStorage, NoOpToolSet};
use rustain::domain::errors::{ProviderError, StorageError};
use rustain::domain::events::AppEvent;
use rustain::domain::models::hooks::{HookEvidence, HookOutcome, HookPhase, HookRequest};
use rustain::domain::models::{
    CompletionOptions, Conversation, EscalationReason, Message, ModelTier, NoticeLevel, StopReason,
    StreamChunk, UsageLedgerEntry,
};
use rustain::domain::ports::{
    HookRunner, HookUnsettled, LedgerReadMode, StreamingProvider, UsageLedgerPort,
};
use rustain::domain::services::approval_runtime::ApprovalRuntime;
use rustain::domain::services::model_router::ResolvedModel;
use rustain::domain::services::tool_scheduler::{ToolScheduler, TurnHooks};
use rustain::infrastructure::runtime::turn::{HookScope, run_turn, with_hooks};
use tokio_util::sync::CancellationToken;

struct Replies(Mutex<VecDeque<Vec<StreamChunk>>>);

#[async_trait]
impl StreamingProvider for Replies {
    async fn stream_completion(
        &self,
        _: Vec<Message>,
        _: CompletionOptions,
    ) -> Result<futures::stream::BoxStream<'static, StreamChunk>, ProviderError> {
        let chunks = self.0.lock().unwrap().pop_front().expect("scripted reply");
        Ok(Box::pin(stream::iter(chunks)))
    }
    async fn abort(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    fn provider_id(&self) -> String {
        "replies".into()
    }
    fn list_models(&self) -> Vec<rustain::domain::models::ModelDescriptor> {
        vec![]
    }
    async fn health_check(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn connectivity_probe(
        &self,
    ) -> Result<rustain::domain::ports::ProbeOutcome, ProviderError> {
        Ok(rustain::domain::ports::ProbeOutcome {
            latency: std::time::Duration::ZERO,
        })
    }
}

struct Ledger {
    refuse: bool,
}

#[async_trait]
impl UsageLedgerPort for Ledger {
    async fn append(&self, _: UsageLedgerEntry) -> Result<(), StorageError> {
        if self.refuse {
            Err(StorageError::NotSupported("refused".into()))
        } else {
            Ok(())
        }
    }
    async fn read_session(&self, _: &str) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Ok(vec![])
    }
    async fn read_since(
        &self,
        _: i64,
        _: LedgerReadMode,
    ) -> Result<Vec<UsageLedgerEntry>, StorageError> {
        Ok(vec![])
    }
}

/// A stop-only runner: its first run reports a failed assertion, later runs pass.
struct Gate {
    runs: AtomicUsize,
}

#[async_trait]
impl HookRunner for Gate {
    fn is_registered(&self, phase: HookPhase) -> bool {
        phase == HookPhase::OnStop
    }
    async fn run(&self, _: HookRequest) -> HookOutcome {
        if self.runs.fetch_add(1, Ordering::SeqCst) == 0 {
            HookOutcome::QualityFailed(HookEvidence::default())
        } else {
            HookOutcome::Passed
        }
    }
    async fn stop_and_join(&self) -> Result<(), HookUnsettled> {
        Ok(())
    }
}

fn end(text: &str, reason: StopReason) -> Vec<StreamChunk> {
    vec![
        StreamChunk::Text {
            content: text.into(),
            parent_tool_use_id: None,
        },
        StreamChunk::TurnComplete {
            stop_reason: reason,
            explicit_terminal: true,
        },
    ]
}

struct Observed {
    terminals: Vec<StopReason>,
    errors: Vec<String>,
    gate_runs: usize,
}

async fn drive(replies: Vec<Vec<StreamChunk>>, refuse_ledger: bool) -> Observed {
    let security = Arc::new(NoOpSecurity);
    let tools = Arc::new(NoOpToolSet);
    let approval = ApprovalRuntime::new(16, Arc::new(NoOpApprovalPersistence));
    let scheduler = ToolScheduler::new(security.clone(), tools.clone(), approval, 16);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let gate = Arc::new(Gate {
        runs: AtomicUsize::new(0),
    });
    let turn = run_turn(
        Arc::new(Replies(Mutex::new(replies.into()))),
        vec![Message {
            role: rustain::domain::models::MessageRole::User,
            content: "hi".into(),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }],
        CompletionOptions {
            reasoning: rustain::domain::models::Reasoning::default(),
            session_id: None,
            model: "test".into(),
            max_tokens: 10,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        },
        tx,
        security,
        tools,
        scheduler,
        "conv-1".into(),
        Arc::new(NoOpStorage),
        Conversation::default(),
        None,
        None,
        CancellationToken::new(),
        Arc::new(Ledger {
            refuse: refuse_ledger,
        }),
        ResolvedModel {
            model: "test".into(),
            tier: ModelTier::CheapAgentic,
            escalation_reason: EscalationReason::None,
        },
        None,
        0,
        None,
        "sess-1".into(),
        rustain::domain::models::TurnOrigin::Interactive,
        false,
        None,
        None,
    );
    let hooks = TurnHooks::new(gate.clone());
    let driven = tokio::spawn(with_hooks(Some(HookScope::Active(hooks)), turn));
    let mut seen = Observed {
        terminals: vec![],
        errors: vec![],
        gate_runs: 0,
    };
    while let Some(event) = rx.recv().await {
        match event {
            AppEvent::ProviderChunk {
                chunk: StreamChunk::TurnComplete { stop_reason, .. },
                ..
            } => seen.terminals.push(stop_reason),
            AppEvent::SystemNotice {
                level: NoticeLevel::Error,
                message,
                ..
            } => seen.errors.push(message),
            // The history owner's side of a repair: the fold is acknowledged as durable.
            AppEvent::HookRepair { ack, .. } => {
                let _ = ack.send(Ok(()));
            }
            _ => {}
        }
    }
    driven.await.unwrap();
    seen.gate_runs = gate.runs.load(Ordering::SeqCst);
    seen
}

#[tokio::test]
async fn a_failed_usage_append_on_a_hook_gated_turn_is_an_explicit_error_never_a_success() {
    let seen = drive(vec![end("answer", StopReason::EndTurn)], true).await;
    assert!(
        !seen.terminals.contains(&StopReason::EndTurn),
        "no success terminal: {:?}",
        seen.terminals
    );
    assert!(
        seen.errors
            .iter()
            .any(|m| m.contains("end-of-turn check did not run")),
        "the 'could not run' outcome is recorded: {:?}",
        seen.errors
    );
    assert_eq!(seen.gate_runs, 0, "the check never ran");
}

#[tokio::test]
async fn a_repair_that_ends_at_the_token_limit_is_never_forwarded_as_a_completed_turn() {
    let seen = drive(
        vec![
            end("first", StopReason::EndTurn),
            end("cut off", StopReason::MaxTokens),
        ],
        false,
    )
    .await;
    assert!(
        seen.terminals.is_empty(),
        "no terminal reaches a forwarder to be buffered as success: {:?}",
        seen.terminals
    );
    assert!(
        seen.errors.iter().any(|m| m.contains("not checked again")),
        "{:?}",
        seen.errors
    );
    assert_eq!(seen.gate_runs, 1, "only the failed first check ran");
}
