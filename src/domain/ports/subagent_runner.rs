use crate::domain::models::conversation_delivery::SessionIncarnation;
use crate::domain::models::owned_work::{LineageSet, OwnedRefusal, WorkPermit};
use crate::domain::models::tab::{ConversationId, TabId};
use crate::domain::models::{
    AgentId, AgentLaunchSpec, CapabilityToken, DelegationRestrictions, SubagentError, TaskHandle,
};
use async_trait::async_trait;
use std::sync::{Arc, OnceLock};
use tokio_util::sync::CancellationToken;

/// The one end-to-end allowance for capturing an isolated child's change: the
/// runner bounds the capture by it and a collector waits at least as long, so a
/// capture that finished within its allowance is never dropped at the handoff.
pub const CAPTURE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(300);

tokio::task_local! {
    /// The immediate parent a root launch is counted under by the runner's
    /// fan-out admission: the launching session (direct task) or the wave's
    /// owning coordinator. Scoped by the caller around `launch`; absent, a root
    /// launch counts against the session root.
    pub static LAUNCH_PARENT: String;
}

tokio::task_local! {
    /// Set around the execution of a tool call that belongs to unattended work (a cron or
    /// channel turn, or a child of one). A child the runner launches inside it is marked
    /// unattended, so no standing grant answers its calls either. A spawned task does not
    /// inherit it; the runner reads it at launch, before it spawns the child.
    static UNATTENDED_CALL: bool;
}

/// Run `f` (one tool call's execution) as unattended work when `unattended` holds.
pub async fn scope_unattended<F: Future>(unattended: bool, f: F) -> F::Output {
    if unattended {
        UNATTENDED_CALL.scope(true, f).await
    } else {
        f.await
    }
}

/// Whether the launch that reads this runs inside unattended work.
pub fn unattended_call() -> bool {
    UNATTENDED_CALL
        .try_with(|unattended| *unattended)
        .unwrap_or(false)
}

/// The conversation session that owns background work: the tab, its conversation and the
/// receiver-issued incarnation of the session. Minted only by the host that owns the tab.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OwnerKey {
    pub tab: TabId,
    pub conversation: ConversationId,
    pub incarnation: SessionIncarnation,
}

/// The route of the concrete provider the parent's turn dispatched to, sampled at that
/// dispatch (never the router's active selection later, never the child's route).
/// `acceptance` is whether that provider can prove the provider accepted an exact request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParentRoute {
    pub provider_id: String,
    pub model: String,
    pub acceptance: bool,
}

/// Where a piece of delegated work came from. One cell per genuine operator turn: the first
/// counted launch seeds it, and a retry or an approval of that turn reuses it. A result-driven
/// turn carries the lineage of the turn whose results it continues, or none.
#[derive(Clone, Debug)]
pub enum WorkOrigin {
    Operator(Arc<OnceLock<LineageSet>>),
    Result(Option<LineageSet>),
}

impl WorkOrigin {
    /// A genuine operator initiation with a lineage cell nothing has seeded yet.
    pub fn operator() -> Self {
        Self::Operator(Arc::new(OnceLock::new()))
    }

    /// One launch scope per member of a batch of `n` launches, reserved as a whole: all or
    /// none. Operator work is ordinary. A result-driven launch spends one unit of its lineage
    /// per member before any effect, and without a lineage it is refused, never run unmetered.
    pub fn reserve_launches(&self, n: usize) -> Result<Vec<LaunchContext>, OwnedRefusal> {
        match self {
            Self::Operator(_) => Ok((0..n).map(|_| LaunchContext::Ordinary).collect()),
            Self::Result(None) => Err(OwnedRefusal::Lineage),
            Self::Result(Some(lineage)) => Ok(lineage
                .reserve(n)?
                .into_iter()
                .map(|permit| LaunchContext::Counted {
                    lineage: lineage.clone(),
                    permit,
                    attachment: None,
                })
                .collect()),
        }
    }
}

/// The trusted description of one background-capable `task` call, built by the host of a
/// writable interactive tab from its own state and handed unchanged from the turn through the
/// scheduler to the tool set. Nothing in it comes from a model; no other host builds one.
#[derive(Clone, Debug)]
pub struct OwnedCall {
    pub owner: OwnerKey,
    pub grant: CapabilityToken,
    pub restrictions: DelegationRestrictions,
    /// The owning session's token: closing, loading or replacing the conversation cancels it;
    /// the end of a turn does not.
    pub session_cancel: CancellationToken,
    pub parent_route: ParentRoute,
    pub origin: WorkOrigin,
}

/// What the host of a turn says about background work for every call of that turn.
#[derive(Clone, Debug)]
pub enum BackgroundHost {
    /// A writable interactive tab's host described the call.
    Owned(OwnedCall),
    /// This host starts no background work; the reason is what the model is told when it
    /// asks for any (for example `ask` is one-shot, and ACP turns start only from a client prompt).
    Refused(&'static str),
    /// The turn's context holds material its operator did not write, so it starts no
    /// background work and a blocking `task` runs as in any turn without owner facts. The
    /// owner may still read what its own tasks wrote: reading launches and spends nothing, and
    /// the text read joins a context that is already tainted.
    ReadOnly {
        call: OwnedCall,
        reason: &'static str,
    },
    /// A child of counted work. It starts no background work, and every plain launch it makes
    /// spends one unit of the lineage its origin carries (or is refused), so work that began
    /// from a result cannot grow beyond its allowance through the child's own delegation.
    Counted(WorkOrigin),
}

/// What a launch carries to the runner. `Ordinary` is trusted foreground work that no lineage
/// counts. `Counted` is metered work: one unit already reserved (`permit`) against `lineage`,
/// and, for a direct background task, the host-owned funding and namespace in `attachment`
/// (a runner that cannot read it refuses the launch).
pub enum LaunchContext {
    Ordinary,
    Counted {
        lineage: LineageSet,
        permit: WorkPermit,
        attachment: Option<Box<dyn std::any::Any + Send>>,
    },
}

tokio::task_local! {
    /// The single-use slot `scope_launch` fills around one `launch(...)` future.
    static LAUNCH_SLOT: std::cell::RefCell<Option<LaunchContext>>;
}

/// Run `f` (the `.launch(...).await` of one child) with `ctx` available to the runner's entry
/// through [`take_launch`]. A context the runner never took, because the launch was refused
/// before its entry, was never used: its unit is refunded. A spawned task does not inherit the
/// slot, so a sibling launched from inside `f` runs without one.
pub async fn scope_launch<F: std::future::Future>(ctx: LaunchContext, f: F) -> F::Output {
    LAUNCH_SLOT
        .scope(std::cell::RefCell::new(Some(ctx)), async {
            let out = f.await;
            if let Some(LaunchContext::Counted { permit, .. }) = take_launch() {
                permit.refund_pre_effect();
            }
            out
        })
        .await
}

/// Take the launch context of the enclosing [`scope_launch`], at most once. `None` outside a
/// scope, after the first take and inside a spawned task.
pub fn take_launch() -> Option<LaunchContext> {
    LAUNCH_SLOT
        .try_with(|slot| slot.borrow_mut().take())
        .ok()
        .flatten()
}

tokio::task_local! {
    /// The origin of the work a caller is about to fan out, scoped by the host around a
    /// wave. Absent: ordinary operator work. A spawned task does not inherit it; the
    /// orchestrator carries each spoke's launch context explicitly.
    pub static LAUNCH_ORIGIN: WorkOrigin;
}

/// Contract for launching a subagent. Implemented by `InProcessSubagentRunner`
/// (Story 10.0, this story) and `BackgroundSubagentRunner` (deferred Story 10.9).
/// Per ADR-10-1: swapping FG↔BG is a composition-root binding decision, not an
/// architectural change. Per ADR-06-09: shared ports (`ProviderPort`,
/// `StoragePort`, `SecurityPort`, `ApprovalRuntime`, `ToolScheduler`, `EventBus`)
/// are passed in via Arc<dyn Trait> at construction time, not on `launch()`.
#[async_trait]
pub trait SubagentRunner: Send + Sync {
    async fn launch(
        &self,
        spec: AgentLaunchSpec,
        cancel: CancellationToken,
        parent: Option<&TaskHandle>,
        agent_id: AgentId,
    ) -> Result<TaskHandle, SubagentError>;

    /// Check a background launch before anything starts, and return the funding it will
    /// run under (a boxed host-owned value the caller hands back as the launch attachment).
    /// `prior` is the funding of the attempt being continued. A runner without owned funding
    /// refuses.
    fn preflight_owned(
        &self,
        _call: &OwnedCall,
        _spec: &AgentLaunchSpec,
        _prior: Option<&(dyn std::any::Any + Send + Sync)>,
    ) -> Result<Box<dyn std::any::Any + Send>, OwnedRefusal> {
        Err(OwnedRefusal::Host)
    }

    /// Story 23.7: the caller of a child whose workspace must outlive its
    /// capture (a Git worktree) confirms the captured change is durably stored
    /// for review, or explicitly discarded. Only then may the runner release the
    /// checkout; without it the checkout is retained for recovery. A runner with
    /// no such workspace ignores it.
    async fn release_capture(&self, _agent_id: &AgentId) {}

    /// Story 23.7: the wave owned by `coordinator` is complete; a runner whose
    /// workspaces pin a baseline per wave releases it once no child is live.
    async fn close_scope(&self, _coordinator: &AgentId) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counted(lineage: &LineageSet) -> LaunchContext {
        let permit = lineage
            .reserve(1)
            .expect("one unit is available")
            .pop()
            .expect("one permit");
        LaunchContext::Counted {
            lineage: lineage.clone(),
            permit,
            attachment: None,
        }
    }

    #[tokio::test]
    async fn the_launch_context_is_consumed_once_and_a_spawned_sibling_has_none() {
        let lineage = LineageSet::seed(2);
        scope_launch(counted(&lineage), async {
            let sibling = tokio::spawn(async { take_launch().is_some() })
                .await
                .expect("sibling joins");
            assert!(!sibling, "a spawned task inherits no launch context");
            assert!(matches!(take_launch(), Some(LaunchContext::Counted { .. })));
            assert!(take_launch().is_none(), "the context is single-use");
        })
        .await;
        assert!(take_launch().is_none(), "nothing outlives the scope");
        assert_eq!(lineage.remaining(), 1, "a consumed permit keeps its debit");
    }

    #[tokio::test]
    async fn a_context_the_runner_never_took_gives_its_unit_back() {
        let lineage = LineageSet::seed(2);
        scope_launch(counted(&lineage), async {}).await;
        assert_eq!(lineage.remaining(), 2);
    }

    #[test]
    fn a_result_origin_without_a_lineage_reserves_nothing() {
        assert_eq!(
            WorkOrigin::Result(None).reserve_launches(1).err(),
            Some(OwnedRefusal::Lineage)
        );
    }

    #[test]
    fn operator_work_is_ordinary_and_unmetered() {
        let origin = WorkOrigin::operator();
        let scopes = origin
            .reserve_launches(3)
            .expect("operator work is never refused");
        assert_eq!(scopes.len(), 3);
        assert!(
            scopes
                .iter()
                .all(|scope| matches!(scope, LaunchContext::Ordinary))
        );
    }

    #[test]
    fn a_result_batch_is_reserved_whole_or_not_at_all() {
        let lineage = LineageSet::seed(2);
        let origin = WorkOrigin::Result(Some(lineage.clone()));
        assert!(origin.reserve_launches(3).is_err());
        assert_eq!(lineage.remaining(), 2, "a refused batch spends nothing");
        let scopes = origin.reserve_launches(2).expect("two units fit");
        assert_eq!(scopes.len(), 2);
        assert_eq!(lineage.remaining(), 0);
    }
}
