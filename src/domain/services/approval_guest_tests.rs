//! A guest's decision on a pending approval (Story 26.4, S4a): consumed once, only if it is
//! still the call that was offered, only for an ordinary call, only while the grant stands.

use super::*;

struct Persistence;

#[async_trait::async_trait]
impl ApprovalPersistencePort for Persistence {
    async fn load(
        &self,
    ) -> Result<SessionApprovalSet, crate::domain::errors::ApprovalPersistenceError> {
        Ok(SessionApprovalSet::default())
    }
    async fn save(
        &self,
        _scope: ApprovalScope,
    ) -> Result<(), crate::domain::errors::ApprovalPersistenceError> {
        Ok(())
    }
}

fn runtime() -> Arc<ApprovalRuntime> {
    ApprovalRuntime::new(64, Arc::new(Persistence))
}

fn own_turn() -> ApprovalSource {
    ApprovalSource::ForegroundTurn {
        conversation_id: "c".into(),
    }
}

async fn pending(
    runtime: &ApprovalRuntime,
    source: ApprovalSource,
    tool: &str,
    risk: ToolRisk,
    restricted: bool,
) -> (RequestId, oneshot::Receiver<ResolvedApproval>) {
    let (id, rx) = runtime
        .request_tainted(
            source,
            tool.into(),
            serde_json::json!({ "file_path": "/w/a", "content": "b" }),
            risk,
            None,
            None,
            restricted,
        )
        .await;
    (id.expect("a pending request"), rx)
}

fn expect<'a>(view: &GuestView, fence: &'a (dyn Fn() -> bool + Send + Sync)) -> GuestExpect<'a> {
    GuestExpect {
        fp: view.fp,
        risk: view.review.risk,
        fence_live: fence,
    }
}

const LIVE: &(dyn Fn() -> bool + Send + Sync) = &|| true;
const FENCED: &(dyn Fn() -> bool + Send + Sync) = &|| false;

#[tokio::test]
async fn allow_once_resolves_the_offered_call_once_as_policy_and_grants_nothing() {
    let rt = runtime();
    let (id, rx) = pending(&rt, own_turn(), "Write", ToolRisk::Standard, false).await;
    let view = rt.guest_view(&id).await.unwrap();
    assert!(view.eligible);

    rt.resolve_guarded(&id, &expect(&view, LIVE), GuestOutcome::AllowOnce)
        .await
        .unwrap();
    let resolved = rx.await.unwrap();
    assert!(matches!(resolved.outcome, ApprovalOutcome::Once));
    assert_eq!(resolved.resolution, PermissionResolution::Policy);
    assert_eq!(resolved.fp, view.fp);
    assert!(
        rt.snapshot_session().await.always_tools.is_empty(),
        "no standing grant follows"
    );

    // Decided: neither a second guest answer nor the local writer finds it.
    assert_eq!(
        rt.resolve_guarded(&id, &expect(&view, LIVE), GuestOutcome::AllowOnce)
            .await
            .unwrap_err(),
        ConsumeRefusal::Gone
    );
    assert!(
        !rt.resolve(&id, ApprovalOutcome::Once, PermissionResolution::Operator)
            .await
    );
}

#[tokio::test]
async fn deny_rejects_the_call_and_counts_it() {
    let rt = runtime();
    let (id, rx) = pending(&rt, own_turn(), "Edit", ToolRisk::Standard, false).await;
    let view = rt.guest_view(&id).await.unwrap();
    rt.resolve_guarded(&id, &expect(&view, LIVE), GuestOutcome::Deny)
        .await
        .unwrap();
    assert!(matches!(
        rx.await.unwrap().outcome,
        ApprovalOutcome::Reject { feedback: None }
    ));
    assert_eq!(rt.rejected_count(), 1);
}

#[tokio::test]
async fn a_changed_call_or_risk_or_a_fenced_grant_consumes_nothing_and_the_writer_still_decides() {
    let rt = runtime();
    let (id, mut rx) = pending(&rt, own_turn(), "Write", ToolRisk::Standard, false).await;
    let view = rt.guest_view(&id).await.unwrap();

    let other_call = GuestExpect {
        fp: crate::domain::models::invocation_fingerprint::InvocationFingerprint([9; 32]),
        risk: view.review.risk,
        fence_live: LIVE,
    };
    assert_eq!(
        rt.resolve_guarded(&id, &other_call, GuestOutcome::AllowOnce)
            .await
            .unwrap_err(),
        ConsumeRefusal::Changed
    );
    let other_risk = GuestExpect {
        fp: view.fp,
        risk: ToolRisk::Safe,
        fence_live: LIVE,
    };
    assert_eq!(
        rt.resolve_guarded(&id, &other_risk, GuestOutcome::AllowOnce)
            .await
            .unwrap_err(),
        ConsumeRefusal::Changed
    );
    assert_eq!(
        rt.resolve_guarded(&id, &expect(&view, FENCED), GuestOutcome::AllowOnce)
            .await
            .unwrap_err(),
        ConsumeRefusal::Fenced
    );
    assert!(matches!(
        rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    // Control: nothing was used up.
    assert!(
        rt.resolve(&id, ApprovalOutcome::Once, PermissionResolution::Operator)
            .await
    );
    assert!(matches!(
        rx.await.unwrap().resolution,
        PermissionResolution::Operator
    ));
}

#[tokio::test]
async fn elevated_restricted_other_party_and_consent_calls_are_not_a_guests_to_decide() {
    let rt = runtime();
    let remote = ApprovalSource::RemotePeer {
        conversation_id: "c".into(),
        peer_id: crate::domain::models::PeerId::from_public_key(&[4; 32]).unwrap(),
        principal: None,
    };
    let cases = [
        ("Bash", own_turn(), ToolRisk::Elevated, false),
        ("Write", own_turn(), ToolRisk::Blocked, false),
        ("Write", own_turn(), ToolRisk::Standard, true),
        ("Write", remote.clone(), ToolRisk::Standard, false),
        (
            "Write",
            ApprovalSource::BackgroundAgent {
                conversation_id: "c".into(),
                task_id: "t".into(),
                subagent_type: "s".into(),
            },
            ToolRisk::Standard,
            false,
        ),
    ];
    for (tool, source, risk, restricted) in cases {
        let (id, mut rx) = pending(&rt, source, tool, risk, restricted).await;
        let view = rt.guest_view(&id).await.unwrap();
        assert!(!view.eligible, "{tool} {risk:?} restricted={restricted}");
        assert_eq!(
            rt.resolve_guarded(&id, &expect(&view, LIVE), GuestOutcome::AllowOnce)
                .await
                .unwrap_err(),
            ConsumeRefusal::NotEligible,
            "{tool} {risk:?} restricted={restricted}"
        );
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }
    // Sender consent is no tool approval at all: not even viewable.
    let (id, _rx) = pending(&rt, remote, "a2a/sender-consent", ToolRisk::Standard, false).await;
    assert!(rt.guest_view(&id).await.is_none());
    let other = GuestExpect {
        fp: crate::domain::models::invocation_fingerprint::InvocationFingerprint([0; 32]),
        risk: ToolRisk::Standard,
        fence_live: LIVE,
    };
    assert_eq!(
        rt.resolve_guarded(&id, &other, GuestOutcome::AllowOnce)
            .await
            .unwrap_err(),
        ConsumeRefusal::NotEligible
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_local_writer_and_a_guest_deciding_together_decide_once() {
    for _ in 0..20 {
        let rt = runtime();
        let (id, rx) = pending(&rt, own_turn(), "Write", ToolRisk::Standard, false).await;
        let view = rt.guest_view(&id).await.unwrap();
        let guest_expect = expect(&view, LIVE);
        let (guest, local) = tokio::join!(
            rt.resolve_guarded(&id, &guest_expect, GuestOutcome::Deny),
            rt.resolve(&id, ApprovalOutcome::Once, PermissionResolution::Operator),
        );
        assert_ne!(guest.is_ok(), local, "exactly one of them decided");
        let resolved = rx.await.unwrap();
        assert_eq!(
            matches!(resolved.outcome, ApprovalOutcome::Once),
            local,
            "the answer is the winner's"
        );
    }
}
