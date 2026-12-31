//! The daemon's decision on a model's request to start a local child agent (Story 26.11).
//!
//! A daemon runs turns nobody is watching: a paired peer's, a room's, a schedule's, a channel
//! sender's. Delegation spends money and acts on the operator's behalf, so it starts only from
//! the turn the local writer typed, while that writer is still attached. This gate is that rule.
//! It is asked when the call reaches the tool set and again immediately before the child starts,
//! and it holds the claim that lets a stop wait for every child it admitted. It never answers
//! an approval: the writer's one-call decision on the launch card is a separate, required step.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::domain::models::turn::TurnRoute;
use crate::domain::ports::{LaunchClaim, LaunchFacts, LaunchGate, LaunchRefusal, LaunchStage};

/// Whether a writer is attached at this moment. Bound by the server once it exists.
pub type WriterLive = Arc<dyn Fn() -> futures::future::BoxFuture<'static, bool> + Send + Sync>;

/// The claims the gate has handed out and not yet seen released.
#[derive(Default)]
struct Claims {
    live: std::sync::atomic::AtomicUsize,
    idle: tokio::sync::Notify,
}

/// The launch gate of one daemon.
pub struct DaemonLaunchGate {
    config: Arc<arc_swap::ArcSwap<crate::domain::models::AppConfig>>,
    writer: OnceLock<WriterLive>,
    stop: CancellationToken,
    claims: Arc<Claims>,
}

impl DaemonLaunchGate {
    pub fn new(config: Arc<arc_swap::ArcSwap<crate::domain::models::AppConfig>>) -> Arc<Self> {
        Arc::new(Self {
            config,
            writer: OnceLock::new(),
            stop: CancellationToken::new(),
            claims: Arc::default(),
        })
    }

    /// Bind the daemon's writer presence. Once; an unbound gate admits nothing.
    pub fn bind_writer(&self, live: WriterLive) -> bool {
        self.writer.set(live).is_ok()
    }

    /// Close admission and cancel every child the gate admitted. Idempotent.
    pub fn close(&self) {
        self.stop.cancel();
    }

    /// Whether admission is closed.
    pub fn is_closed(&self) -> bool {
        self.stop.is_cancelled()
    }

    /// Wait until every admitted launch has ended (the child settled or its call dropped).
    pub async fn settled(&self) {
        use std::sync::atomic::Ordering;
        loop {
            let woken = self.claims.idle.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if self.claims.live.load(Ordering::SeqCst) == 0 {
                return;
            }
            woken.await;
        }
    }

    fn claim(&self) -> LaunchClaim {
        use std::sync::atomic::Ordering;
        self.claims.live.fetch_add(1, Ordering::SeqCst);
        let claims = Arc::clone(&self.claims);
        LaunchClaim::new(move || {
            if claims.live.fetch_sub(1, Ordering::SeqCst) == 1 {
                claims.idle.notify_waiters();
            }
        })
        .stopped_by(self.stop.clone())
    }
}

/// Where a turn that is not the operator's came from, in the words of a refusal.
fn origin_words(route: TurnRoute) -> &'static str {
    match route {
        TurnRoute::Interactive => "the operator",
        TurnRoute::Acp => "an ACP client",
        TurnRoute::RemotePeer => "a paired peer",
        TurnRoute::LocalSession => "another local session",
        TurnRoute::Room => "a shared room",
        TurnRoute::Subagent => "a child agent",
        TurnRoute::Cron => "a scheduled job",
        TurnRoute::Channel => "a channel message",
    }
}

fn refuse(why: &str) -> LaunchRefusal {
    LaunchRefusal(format!("{why} Nothing was started."))
}

#[async_trait]
impl LaunchGate for DaemonLaunchGate {
    fn route_refusal(&self, route: Option<TurnRoute>) -> Option<LaunchRefusal> {
        match route {
            Some(TurnRoute::Interactive) => None,
            Some(other) => Some(refuse(&format!(
                "Delegation starts only from the operator's own turn; this turn came from {}.",
                origin_words(other)
            ))),
            None => Some(refuse(
                "Delegation starts only from the operator's own turn, and the turn that made this call could not be identified.",
            )),
        }
    }

    async fn admit(
        &self,
        facts: &LaunchFacts,
        stage: LaunchStage,
    ) -> Result<LaunchClaim, LaunchRefusal> {
        let refuse = |why: String| Err(LaunchRefusal(format!("{why} Nothing was started.")));
        if self.stop.is_cancelled() {
            return refuse("The daemon is stopping.".to_owned());
        }
        if let Some(refusal) = self.route_refusal(facts.route) {
            return Err(refusal);
        }
        if self.config.load().subagents.isolation
            != crate::domain::models::SubagentIsolation::Scratch
        {
            return refuse(
                "The configured subagent isolation is not available to the daemon; it launches only plain foreground workers."
                    .to_owned(),
            );
        }
        let Some(writer) = self.writer.get() else {
            return refuse("No operator is attached to approve a launch.".to_owned());
        };
        if !writer().await {
            return refuse("No operator is attached to approve a launch.".to_owned());
        }
        Ok(match stage {
            LaunchStage::Call => LaunchClaim::none(),
            LaunchStage::BeforeStart => self.claim(),
        })
    }
}
