//! The point where a host decides whether a model's `task` call may start a child (Story 26.11).
//!
//! The standalone terminal needs no gate: its operator is at the keyboard of the turn that asks.
//! A daemon has turns nobody is watching (a peer, a room, a schedule, a channel), so it binds a
//! [`LaunchGate`] to the provider. The gate is asked twice for one launch: when the call reaches
//! the tool set, and again immediately before the runner starts the child. Both times it is told
//! the call's own trusted facts, never anything the model wrote.

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::domain::models::turn::TurnRoute;

/// What a launch call is, as the tool set knows it from the turn that issued it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchFacts {
    /// The route of the turn that made the call; `None` when the call carried none, which no
    /// gate may treat as the operator's.
    pub route: Option<TurnRoute>,
    /// The conversation the call was made in.
    pub conversation_id: String,
    /// The writer lease (connection id) whose one-call decision released this call. `None`
    /// when no writer decided it, which no gate may treat as approved.
    pub lease: Option<u64>,
    /// The launching turn holds text another party wrote, or its history does: the worker
    /// inherits that taint.
    pub tainted: bool,
}

/// What the scheduler knows of one call that the tool it runs must not be left to guess:
/// who decided it and whether the turn behind it is tainted. Scoped around that one call's
/// execution; nothing a model wrote can reach it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallContext {
    pub lease: Option<u64>,
    pub tainted: bool,
}

tokio::task_local! {
    /// The [`CallContext`] of the call being executed.
    pub static CALL_CONTEXT: CallContext;
    /// Set around a worker's launch when its launching turn was tainted: the runner marks the
    /// worker's node tainted before it can run anything.
    pub static LAUNCH_TAINTED: bool;
    /// The node label a launching host gives the worker (its recovery identity).
    pub static LAUNCH_LABEL: &'static str;
}

/// When the gate is asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchStage {
    /// The call reached the tool set; nothing has been resolved or reserved yet.
    Call,
    /// Immediately before the runner starts the child: the last point before any effect.
    BeforeStart,
}

/// A refusal, in the words the model and the operator are shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchRefusal(pub String);

/// Held by one admitted launch from admission until the child has settled. Dropping it ends the
/// launch's claim on the gate; the gate's shutdown waits for every claim to end, and can cancel
/// the child through [`LaunchClaim::bind`].
pub struct LaunchClaim {
    release: Option<Box<dyn FnOnce() + Send>>,
    stop: Option<CancellationToken>,
    ended: CancellationToken,
}

impl LaunchClaim {
    /// A claim that runs `on_release` exactly once when it ends.
    pub fn new(on_release: impl FnOnce() + Send + 'static) -> Self {
        Self {
            release: Some(Box::new(on_release)),
            stop: None,
            ended: CancellationToken::new(),
        }
    }

    /// A claim nothing waits on.
    pub fn none() -> Self {
        Self {
            release: None,
            stop: None,
            ended: CancellationToken::new(),
        }
    }

    /// The gate's stop cancels the child this claim covers.
    #[must_use]
    pub fn stopped_by(mut self, stop: CancellationToken) -> Self {
        self.stop = Some(stop);
        self
    }

    /// `cancel`, additionally cancelled when the gate stops. The watcher ends with the claim.
    pub fn bind(&self, cancel: CancellationToken) -> CancellationToken {
        let Some(stop) = self.stop.clone() else {
            return cancel;
        };
        let linked = cancel.child_token();
        // A stop that already fired reaches the child synchronously, not through a task
        // that may be scheduled after the stop's drain looked.
        if stop.is_cancelled() {
            linked.cancel();
        }
        let (watched, ended) = (linked.clone(), self.ended.clone());
        tokio::spawn(async move {
            tokio::select! {
                () = stop.cancelled() => watched.cancel(),
                () = ended.cancelled() => {}
                () = watched.cancelled() => {}
            }
        });
        linked
    }
}

impl Drop for LaunchClaim {
    fn drop(&mut self) {
        self.ended.cancel();
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

/// The host's decision on one launch.
#[async_trait]
pub trait LaunchGate: Send + Sync {
    /// The refusal a call from `route` meets whatever else holds, when the route alone decides
    /// it. Asked before any approval card is raised, so a launch that cannot be allowed is
    /// never offered to a writer.
    fn route_refusal(&self, _route: Option<TurnRoute>) -> Option<LaunchRefusal> {
        None
    }

    /// Decide whether the call described by `facts` may start a child at `stage`.
    ///
    /// # Errors
    /// [`LaunchRefusal`] when nothing may start; the refusal is returned to the model as the
    /// tool's error and no provider request, node or slot has been made.
    async fn admit(
        &self,
        facts: &LaunchFacts,
        stage: LaunchStage,
    ) -> Result<LaunchClaim, LaunchRefusal>;
}

tokio::task_local! {
    /// The facts of the launch call the tool set is dispatching, scoped around that one call
    /// so the provider reads them at [`LaunchStage::BeforeStart`]. Nothing a model wrote can
    /// reach it, and a spawned task does not inherit it.
    pub static LAUNCH_FACTS: LaunchFacts;
}
