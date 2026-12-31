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

/// Whether writer lease `n` (a connection id) is the live one at this moment. Bound by the
/// server once it exists.
pub type LeaseLive = Arc<dyn Fn(u64) -> bool + Send + Sync>;

/// The claims the gate has handed out and not yet seen released.
#[derive(Default)]
struct Claims {
    live: std::sync::atomic::AtomicUsize,
    idle: tokio::sync::Notify,
}

/// The launch gate of one daemon.
pub struct DaemonLaunchGate {
    config: Arc<arc_swap::ArcSwap<crate::domain::models::AppConfig>>,
    lease_live: OnceLock<LeaseLive>,
    stop: CancellationToken,
    claims: Arc<Claims>,
}

impl DaemonLaunchGate {
    pub fn new(config: Arc<arc_swap::ArcSwap<crate::domain::models::AppConfig>>) -> Arc<Self> {
        Arc::new(Self {
            config,
            lease_live: OnceLock::new(),
            stop: CancellationToken::new(),
            claims: Arc::default(),
        })
    }

    /// Bind the daemon's writer lease check. Once; an unbound gate admits nothing.
    pub fn bind_lease(&self, live: LeaseLive) -> bool {
        self.lease_live.set(live).is_ok()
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
        // The claim comes first, before anything is awaited or checked: a stop either sees it
        // (and waits for it) or this admission sees the stop. A refusal drops it again.
        let claim = match stage {
            LaunchStage::Call => LaunchClaim::none(),
            LaunchStage::BeforeStart => self.claim(),
        };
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
        // A worker's attempts cannot be reserved against the daily cap yet, so with one
        // configured nothing is started rather than spent beyond it unseen.
        if self.config.load().budget.daily_limit_usd.is_some() {
            return refuse(
                "A daily spend cap is configured and a worker's spend cannot be reserved against it."
                    .to_owned(),
            );
        }
        // The launch is the one the writer who holds the lease decided: not any writer, and not
        // a call no writer decided.
        let decided_by_live_lease = match (facts.lease, self.lease_live.get()) {
            (Some(lease), Some(live)) => live(lease),
            _ => false,
        };
        if !decided_by_live_lease {
            return refuse("The writer who approved this launch is no longer attached.".to_owned());
        }
        Ok(claim)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate_with_lease(live: u64) -> Arc<DaemonLaunchGate> {
        let gate = DaemonLaunchGate::new(Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::domain::models::AppConfig::default(),
        )));
        gate.bind_lease(Arc::new(move |lease| lease == live));
        gate
    }

    fn facts(lease: Option<u64>) -> LaunchFacts {
        LaunchFacts {
            route: Some(TurnRoute::Interactive),
            conversation_id: "c".into(),
            lease,
            tainted: false,
        }
    }

    #[tokio::test]
    async fn a_launch_needs_the_lease_that_decided_it_not_any_writer() {
        let gate = gate_with_lease(5);
        // Another writer holds the lease now: the one who approved is gone.
        assert!(
            gate.admit(&facts(Some(4)), LaunchStage::BeforeStart)
                .await
                .is_err()
        );
        // A call no writer decided is not approved.
        assert!(gate.admit(&facts(None), LaunchStage::Call).await.is_err());
        assert!(
            gate.admit(&facts(Some(5)), LaunchStage::BeforeStart)
                .await
                .is_ok()
        );
        assert_eq!(
            gate.claims.live.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[tokio::test]
    async fn a_refused_admission_holds_no_claim_and_a_close_waits_for_an_admitted_one() {
        let gate = gate_with_lease(5);
        let claim = gate
            .admit(&facts(Some(5)), LaunchStage::BeforeStart)
            .await
            .expect("admitted");
        gate.close();
        // Admission is closed with the stop: a later launch is refused and leaves no claim.
        assert!(
            gate.admit(&facts(Some(5)), LaunchStage::BeforeStart)
                .await
                .is_err()
        );
        assert_eq!(
            gate.claims.live.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        // The stop reaches the admitted child's token with no scheduling in between.
        let token = claim.bind(CancellationToken::new());
        assert!(token.is_cancelled());
        let waiting = tokio::time::timeout(std::time::Duration::from_millis(50), gate.settled());
        assert!(waiting.await.is_err(), "settled while a claim was live");
        drop(claim);
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.settled())
            .await
            .expect("settled once the claim ended");
    }

    #[tokio::test]
    async fn a_daily_cap_refuses_the_launch() {
        let mut config = crate::domain::models::AppConfig::default();
        config.budget.daily_limit_usd = Some(1.0);
        let gate = DaemonLaunchGate::new(Arc::new(arc_swap::ArcSwap::from_pointee(config)));
        gate.bind_lease(Arc::new(|_| true));
        assert!(
            gate.admit(&facts(Some(1)), LaunchStage::Call)
                .await
                .is_err()
        );
    }
}
