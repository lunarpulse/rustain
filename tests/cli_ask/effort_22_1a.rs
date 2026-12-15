//! Story 22.1a AC8/AC9 through `run_ask_core`: the configured effort reaches the
//! provider as the resolved value, and an adjustment is said on stderr.

use std::io::Cursor;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream;
use rustain::domain::models::reasoning::{
    CapabilitySource, EffortSet, ReasoningCapability, ReasoningFact, ReasoningSupport,
};
use rustain::domain::models::{
    CompletionOptions, Effort, Message, ModelDescriptor, Reasoning, StopReason, StreamChunk,
};
use rustain::domain::ports::StreamingProvider;

use super::{build_test_core, default_config, make_opts};

struct Capture {
    fact: Option<ReasoningCapability>,
    seen: Mutex<Option<Reasoning>>,
}

impl Capture {
    fn new(fact: Option<ReasoningCapability>) -> Arc<Self> {
        Arc::new(Self {
            fact,
            seen: Mutex::new(None),
        })
    }
}

#[async_trait]
impl StreamingProvider for Capture {
    async fn stream_completion(
        &self,
        _messages: Vec<Message>,
        options: CompletionOptions,
    ) -> Result<
        futures::stream::BoxStream<'static, StreamChunk>,
        rustain::domain::errors::ProviderError,
    > {
        *self.seen.lock().unwrap() = Some(options.reasoning);
        Ok(Box::pin(stream::iter(vec![
            StreamChunk::Text {
                content: "ok".into(),
                parent_tool_use_id: None,
            },
            StreamChunk::TurnComplete {
                stop_reason: StopReason::EndTurn,
                explicit_terminal: true,
            },
        ])))
    }
    async fn abort(&self) -> Result<(), rustain::domain::errors::ProviderError> {
        Ok(())
    }
    fn provider_id(&self) -> String {
        "capture".into()
    }
    fn list_models(&self) -> Vec<ModelDescriptor> {
        let Some(capability) = self.fact else {
            return vec![];
        };
        vec![ModelDescriptor {
            model_id: default_config().model,
            display_name: "m".into(),
            provider_id: "capture".into(),
            context_window: 100_000,
            capabilities: Default::default(),
            pricing_tier: None,
            stale: false,
            wire_model_id: None,
            reasoning: Some(ReasoningFact::new(capability, CapabilitySource::Discovered)),
        }]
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

async fn ask(
    provider: &Arc<Capture>,
    effort: Reasoning,
    final_message_only: bool,
) -> (Option<Reasoning>, String) {
    let core = build_test_core(provider.clone());
    let mut config = default_config();
    config.effort = effort;
    let mut opts = make_opts("test");
    opts.final_message_only = final_message_only;
    let (mut stdout, mut stderr) = (Cursor::new(Vec::new()), Cursor::new(Vec::new()));
    let exit = rustain::adapters::cli::ask::run_ask_core(
        provider.clone(),
        core,
        opts,
        &config,
        std::path::Path::new("/tmp/test-ask"),
        &mut stdout,
        &mut stderr,
    )
    .await;
    assert_eq!(exit, ExitCode::SUCCESS);
    let seen = *provider.seen.lock().unwrap();
    (seen, String::from_utf8(stderr.into_inner()).unwrap())
}

fn tiers(efforts: &[Effort]) -> ReasoningCapability {
    ReasoningCapability::Reasoning(ReasoningSupport {
        efforts: EffortSet::of(efforts.iter().copied()),
        default: None,
        can_disable: true,
        mechanism: None,
    })
}

#[tokio::test]
async fn story22_1a_a_supported_effort_is_sent_and_needs_no_notice() {
    let provider = Capture::new(Some(tiers(&[Effort::Low, Effort::High])));
    let (seen, stderr) = ask(&provider, Reasoning::Effort(Effort::High), false).await;
    assert_eq!(seen, Some(Reasoning::Effort(Effort::High)));
    assert!(!stderr.contains("Effort"), "{stderr}");
}

#[tokio::test]
async fn story22_1a_k1_a_clamped_effort_says_so_on_stderr_only() {
    let provider = Capture::new(Some(tiers(&[Effort::Low, Effort::High])));
    let (seen, stderr) = ask(&provider, Reasoning::Effort(Effort::Medium), false).await;
    assert_eq!(seen, Some(Reasoning::Effort(Effort::Low)));
    assert!(
        stderr.contains("Effort medium requested, low used"),
        "{stderr}"
    );
    // `--final-message-only` keeps stderr quiet.
    let (_, quiet) = ask(&provider, Reasoning::Effort(Effort::Medium), true).await;
    assert!(!quiet.contains("Effort"), "{quiet}");
}

#[tokio::test]
async fn story22_1a_a_known_non_reasoning_model_gets_nothing() {
    let provider = Capture::new(Some(ReasoningCapability::NonReasoning));
    let (seen, stderr) = ask(&provider, Reasoning::Effort(Effort::High), false).await;
    assert_eq!(seen, Some(Reasoning::ModelDefault));
    assert!(stderr.contains("does not reason"), "{stderr}");
    // `off` is already satisfied: nothing sent, nothing said.
    let (seen, stderr) = ask(&provider, Reasoning::Off, false).await;
    assert_eq!(seen, Some(Reasoning::ModelDefault));
    assert!(!stderr.contains("Effort"), "{stderr}");
}

#[tokio::test]
async fn story22_1a_an_unknown_model_is_sent_the_request_and_reported_unverified() {
    let provider = Capture::new(None);
    let (seen, stderr) = ask(&provider, Reasoning::Effort(Effort::High), false).await;
    assert_eq!(seen, Some(Reasoning::Effort(Effort::High)));
    assert!(stderr.contains("not known"), "{stderr}");
}

#[tokio::test]
async fn story22_1a_i1_the_default_sends_the_default_and_says_nothing() {
    let provider = Capture::new(Some(ReasoningCapability::NonReasoning));
    let (seen, stderr) = ask(&provider, Reasoning::ModelDefault, false).await;
    assert_eq!(seen, Some(Reasoning::ModelDefault));
    assert!(!stderr.contains("Effort"), "{stderr}");
}
