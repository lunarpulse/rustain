//! Story 26.5 (AC2, AC3): what the runner's children report as their own spend, through real
//! launches. Each provider answers a scripted number of requests and then hangs, so a child is
//! live with its next operation's reservation held when the roster is read.

use super::*;
use crate::domain::models::PricingConfig;
use crate::domain::models::subagent_view::{
    ChildUsage, CostReading, EffectiveLimits, InconclusiveCharge, MeasuredUsage,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Answers its first requests from `steps`; any later request never answers.
struct Scripted {
    steps: Vec<Vec<StreamChunk>>,
    requests: AtomicUsize,
    arrived: tokio::sync::Notify,
}

impl Scripted {
    fn new(steps: Vec<Vec<StreamChunk>>) -> Arc<Self> {
        Arc::new(Self {
            steps,
            requests: AtomicUsize::new(0),
            arrived: tokio::sync::Notify::new(),
        })
    }

    /// Wait until at least `count` requests were opened. A request is reserved before it opens
    /// and the one before it has settled, so the roster is then in a known state.
    async fn requests(&self, count: usize) {
        tokio::time::timeout(HANG_BACKSTOP, async {
            while self.requests.load(Ordering::SeqCst) < count {
                self.arrived.notified().await;
            }
        })
        .await
        .expect("the child opens its request");
    }
}

#[async_trait::async_trait]
impl StreamingProvider for Scripted {
    fn default_context_window(&self, _model: &str) -> Option<u32> {
        Some(100_000)
    }

    async fn stream_completion(
        &self,
        _messages: Vec<Message>,
        _options: CompletionOptions,
    ) -> Result<BoxStream<'static, StreamChunk>, crate::domain::errors::ProviderError> {
        let index = self.requests.fetch_add(1, Ordering::SeqCst);
        self.arrived.notify_one();
        match self.steps.get(index) {
            Some(chunks) => Ok(Box::pin(futures::stream::iter(chunks.clone()))),
            None => Ok(Box::pin(futures::stream::pending())),
        }
    }

    async fn abort(&self) -> Result<(), crate::domain::errors::ProviderError> {
        Ok(())
    }

    fn provider_id(&self) -> String {
        "a".into()
    }

    fn list_models(&self) -> Vec<ModelDescriptor> {
        vec![]
    }

    async fn health_check(&self) -> Result<(), crate::domain::errors::ProviderError> {
        Ok(())
    }

    async fn connectivity_probe(
        &self,
    ) -> Result<crate::domain::ports::ProbeOutcome, crate::domain::errors::ProviderError> {
        Ok(crate::domain::ports::ProbeOutcome {
            latency: std::time::Duration::ZERO,
        })
    }
}

/// One answered request: it reports `input` tokens (counters observed) and asks for a tool, so
/// the child goes on to a second request.
fn tool_turn(input: u32) -> Vec<StreamChunk> {
    vec![
        StreamChunk::Usage {
            usage: crate::domain::models::UsageInfo {
                input_tokens: input,
                output_tokens: 0,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
                reasoning_tokens: None,
                counters_observed: true,
            },
            session_id: None,
        },
        StreamChunk::ToolUse {
            id: "probe".into(),
            name: "Read".into(),
            input: serde_json::json!({"file_path": "no-such-file-26-5.txt"}),
        },
        StreamChunk::TurnComplete {
            stop_reason: crate::domain::models::StopReason::ToolUse,
            explicit_terminal: true,
        },
    ]
}

/// A price table for route `a/m`, input and output micro-dollars per token.
fn table(input_per_million: f64, output_per_million: f64) -> HashMap<String, PricingConfig> {
    HashMap::from([(
        "a/m".to_string(),
        PricingConfig {
            input_per_million,
            output_per_million,
            cache_creation_per_million: None,
            cache_read_per_million: None,
            reasoning_per_million: None,
        },
    )])
}

async fn routed_runner(
    provider: Arc<Scripted>,
    policy: crate::infrastructure::subagent::ChildBudgetPolicy,
    workspace: &std::path::Path,
) -> InProcessSubagentRunner {
    let pinned = Arc::new(PinnedOnly(provider)) as Arc<dyn StreamingProvider>;
    let (runner, _, _) = make_runner_with_provider(workspace, false, pinned).await;
    runner
        .with_ledger(Arc::new(NullLedger))
        .with_child_budget(policy)
}

fn policy(
    tokens: Option<u64>,
    cost: Option<u64>,
    pricing: HashMap<String, PricingConfig>,
) -> crate::infrastructure::subagent::ChildBudgetPolicy {
    crate::infrastructure::subagent::ChildBudgetPolicy::new(tokens, cost, pricing)
        .expect("a dimension is configured")
}

async fn launch(runner: &InProcessSubagentRunner, parent: Option<&TaskHandle>) -> TaskHandle {
    runner
        .launch(
            routed_spec(),
            CancellationToken::new(),
            parent,
            AgentId::new(),
        )
        .await
        .expect("the child is admitted")
}

async fn usage_of(runner: &InProcessSubagentRunner, child: &TaskHandle) -> ChildUsage {
    runner
        .registry()
        .roster_usage()
        .await
        .remove(&child.agent_id)
        .expect("the child has an allowance, so it reports usage")
}

async fn held_micros(runner: &InProcessSubagentRunner, child: &TaskHandle) -> Option<u64> {
    runner
        .child_spends
        .lock()
        .await
        .get(&child.agent_id)
        .expect("a live child's allowance")
        .remaining()
        .1
}

#[tokio::test]
async fn story26_5_two_children_priced_differently_each_show_only_their_own_measured_spend() {
    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // Half a micro-dollar per token: 840 001 tokens settle as 420 001 micro-dollars (a half
    // is never an integer that float rounding could move).
    let provider_a = Scripted::new(vec![tool_turn(840_001)]);
    let runner_a = routed_runner(
        provider_a.clone(),
        policy(None, Some(2_000_000), table(0.5, 2.0)),
        dir_a.path(),
    )
    .await;
    // A quarter: 720 002 tokens settle as 180 001, under a token cap and no cost cap.
    let provider_b = Scripted::new(vec![tool_turn(720_002)]);
    let runner_b = routed_runner(
        provider_b.clone(),
        policy(Some(10_000_000), None, table(0.25, 1.0)),
        dir_b.path(),
    )
    .await;
    let (a, b) = (launch(&runner_a, None).await, launch(&runner_b, None).await);
    provider_a.requests(2).await;
    provider_b.requests(2).await;

    assert_eq!(
        usage_of(&runner_a, &a).await,
        ChildUsage {
            measured: MeasuredUsage {
                operations: 1,
                tokens: 840_001,
                cost: CostReading::Known { micros: 420_001 },
            },
            inconclusive: InconclusiveCharge::default(),
            limits: EffectiveLimits {
                tokens: None,
                cost_micros: Some(2_000_000),
            },
        },
        "a cost cap shows the measured spend against it"
    );
    assert_eq!(
        usage_of(&runner_b, &b).await,
        ChildUsage {
            measured: MeasuredUsage {
                operations: 1,
                tokens: 720_002,
                cost: CostReading::Known { micros: 180_001 },
            },
            inconclusive: InconclusiveCharge::default(),
            limits: EffectiveLimits {
                tokens: Some(10_000_000),
                cost_micros: None,
            },
        },
        "no cost cap: the spend alone, priced from its own operation, and the token unit kept"
    );
    // Positive control: the second request of `a` holds a reservation, and none of it is in
    // the measured figure above.
    assert!(
        held_micros(&runner_a, &a).await < Some(2_000_000 - 420_001),
        "the hold is real"
    );
    a.cancel.cancel();
    b.cancel.cancel();
}

#[tokio::test]
async fn story26_5_an_unpriced_route_is_unpriced_and_a_child_that_has_not_answered_is_absent() {
    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // A token cap and no price for the route: the tokens are known, the dollars are not.
    let provider_a = Scripted::new(vec![tool_turn(1_000)]);
    let runner_a = routed_runner(
        provider_a.clone(),
        policy(Some(10_000_000), None, HashMap::new()),
        dir_a.path(),
    )
    .await;
    // Its first request is still open: only a reservation is held.
    let provider_b = Scripted::new(Vec::new());
    let runner_b = routed_runner(
        provider_b.clone(),
        policy(None, Some(2_000_000), table(0.5, 2.0)),
        dir_b.path(),
    )
    .await;
    let (a, b) = (launch(&runner_a, None).await, launch(&runner_b, None).await);
    provider_a.requests(2).await;
    provider_b.requests(1).await;

    let unpriced = usage_of(&runner_a, &a).await;
    assert_eq!(unpriced.measured.tokens, 1_000);
    assert_eq!(unpriced.measured.cost, CostReading::Unpriced);

    let absent = usage_of(&runner_b, &b).await;
    assert_eq!(absent.measured, MeasuredUsage::default(), "absent, not $0");
    assert_eq!(absent.inconclusive, InconclusiveCharge::default());
    assert_eq!(absent.limits.cost_micros, Some(2_000_000));
    assert!(
        held_micros(&runner_b, &b).await < Some(2_000_000),
        "a reservation is held, and it is not spend"
    );
    a.cancel.cancel();
    b.cancel.cancel();
}

#[tokio::test]
async fn story26_5_a_nested_child_is_its_own_row_and_its_parents_figures_exclude_it() {
    let dir = tempfile::tempdir().unwrap();
    let child_provider = Scripted::new(vec![tool_turn(840_001)]);
    let runner = routed_runner(
        child_provider.clone(),
        policy(None, Some(2_000_000), table(0.5, 2.0)),
        dir.path(),
    )
    .await;
    // The parent's own first request never answers: it has spent nothing itself.
    let parent_provider = Scripted::new(Vec::new());
    let mut parent_runner = runner.clone();
    parent_runner.provider = Arc::new(PinnedOnly(parent_provider.clone()));
    let parent = launch(&parent_runner, None).await;
    parent_provider.requests(1).await;
    let nested = launch(&runner, Some(&parent)).await;
    child_provider.requests(2).await;

    let nested_usage = usage_of(&runner, &nested).await;
    assert_eq!(
        nested_usage.measured.cost,
        CostReading::Known { micros: 420_001 }
    );
    let parent_usage = usage_of(&runner, &parent).await;
    assert_eq!(
        parent_usage.measured,
        MeasuredUsage::default(),
        "the parent's row does not repeat its child's spend"
    );
    // Positive control: the child's spend really was debited from the parent's allowance, so
    // adding the parent's inclusive figure to its child's would have counted it twice.
    assert!(
        held_micros(&runner, &parent).await < Some(2_000_000 - 420_001),
        "the parent's allowance paid for the nested child"
    );
    parent.cancel.cancel();
    nested.cancel.cancel();
}

#[tokio::test]
async fn story26_5_a_failed_attempt_keeps_the_usage_its_child_settled() {
    let dir = tempfile::tempdir().unwrap();
    // First request: measured. Second: text and then the stream just ends, never the provider's
    // own terminal, so the child fails and that operation's usage is not established.
    let provider = Scripted::new(vec![
        tool_turn(840_001),
        vec![StreamChunk::Text {
            content: "partial...".into(),
            parent_tool_use_id: None,
        }],
    ]);
    let runner = routed_runner(
        provider.clone(),
        policy(None, Some(2_000_000), table(0.5, 2.0)),
        dir.path(),
    )
    .await;
    let mut child = launch(&runner, None).await;
    assert_eq!(await_terminal(&mut child).await, NodeState::Failed);
    tokio::time::timeout(HANG_BACKSTOP, async {
        while runner
            .registry()
            .list()
            .await
            .iter()
            .any(|entry| entry.agent_id == child.agent_id)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the bridge removes the failed node");

    // The node is gone; the attempt is kept with its usage, once the runner has settled it.
    let kept = tokio::time::timeout(HANG_BACKSTOP, async {
        loop {
            let attempts = runner.registry().terminal_attempts().await;
            if let Some(usage) = attempts.first().and_then(|attempt| attempt.usage.clone())
                && usage.inconclusive.operations == 1
            {
                break (attempts, usage);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the attempt keeps its settled usage");
    let (attempts, usage) = kept;
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].row.agent_id, child.agent_id);
    assert!(!attempts[0].parent_finished, "its parent is the session");
    assert_eq!(
        usage.measured,
        MeasuredUsage {
            operations: 1,
            tokens: 840_001,
            cost: CostReading::Known { micros: 420_001 },
        },
        "the answered operation is a measurement"
    );
    assert_eq!(
        usage.inconclusive.operations, 1,
        "the abandoned one is a charge"
    );
    assert!(usage.inconclusive.cost_micros > 0);
}
