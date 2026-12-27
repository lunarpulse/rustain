//! The room seams of the approval runtime (Story 28.5): the listing of waits and the room
//! fallback's guarded consume, against a real pending table.

use std::time::{Duration, Instant};

use super::*;
use crate::domain::models::RoomPrincipal;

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

fn principal() -> RoomPrincipal {
    RoomPrincipal::new(&"a".repeat(64)).unwrap()
}

fn scope() -> RoomScope {
    RoomScope {
        principal: principal(),
        conversation: "c".into(),
    }
}

fn from_room() -> ApprovalSource {
    ApprovalSource::Room {
        conversation_id: "c".into(),
        principal: principal(),
    }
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
    tainted: bool,
) -> (RequestId, oneshot::Receiver<ResolvedApproval>) {
    let (id, rx) = runtime
        .request_tainted(
            source,
            tool.into(),
            serde_json::json!({ "file_path": "/w/a", "content": "b" }),
            risk,
            None,
            None,
            tainted,
        )
        .await;
    (id.expect("a pending request"), rx)
}

const LIVE: &(dyn Fn() -> bool + Send + Sync) = &|| true;
const FENCED: &(dyn Fn() -> bool + Send + Sync) = &|| false;

fn expect(
    call: &RoomCall,
    fence: &'static (dyn Fn() -> bool + Send + Sync),
) -> GuestExpect<'static> {
    GuestExpect {
        fp: call.fp,
        risk: call.review.risk,
        fence_live: fence,
    }
}

#[tokio::test]
async fn waits_list_class_and_age_from_insertion_for_the_bound_session_only() {
    let rt = runtime();
    let (ordinary, _a) = pending(&rt, from_room(), "Write", ToolRisk::Standard, false).await;
    let (elevated, _b) = pending(&rt, own_turn(), "Bash", ToolRisk::Elevated, false).await;
    let (tainted, _c) = pending(&rt, own_turn(), "Write", ToolRisk::Standard, true).await;
    let other = ApprovalSource::ForegroundTurn {
        conversation_id: "another".into(),
    };
    let (_elsewhere, _d) = pending(&rt, other, "Write", ToolRisk::Standard, false).await;

    let now = Instant::now() + Duration::from_secs(300);
    let waits = rt.pending_room_waits("c", now).await;
    let by_id = |id: &RequestId| waits.iter().find(|wait| &wait.id == id).unwrap();
    assert_eq!(waits.len(), 3, "another session's call is not listed");
    assert_eq!(by_id(&ordinary).kind, WaitKind::Ordinary);
    assert_eq!(by_id(&elevated).kind, WaitKind::Elevated);
    assert_eq!(
        by_id(&tainted).kind,
        WaitKind::Elevated,
        "taint is protected"
    );
    assert!(
        waits
            .iter()
            .all(|wait| wait.age >= Duration::from_secs(299))
    );
    assert!(
        waits
            .windows(2)
            .all(|pair| pair[0].instance < pair[1].instance),
        "oldest first"
    );
}

#[tokio::test]
async fn sender_consent_of_the_session_is_a_consent_wait() {
    let rt = runtime();
    let peer = crate::domain::models::PeerId::from_public_key(&[4; 32]).unwrap();
    let source = ApprovalSource::RemotePeer {
        conversation_id: "c".into(),
        peer_id: peer,
        principal: None,
    };
    let (id, _rx) = pending(&rt, source, "a2a/sender-consent", ToolRisk::Standard, false).await;
    let waits = rt.pending_room_waits("c", Instant::now()).await;
    assert_eq!(waits.len(), 1);
    assert_eq!((&waits[0].id, waits[0].kind), (&id, WaitKind::Consent));
    assert!(rt.room_call(&id, &scope()).await.is_none());
}

#[tokio::test]
async fn a_room_origin_call_is_allowed_once_by_the_fallback_and_grants_nothing() {
    let rt = runtime();
    let (id, rx) = pending(&rt, from_room(), "Write", ToolRisk::Standard, false).await;
    let call = rt.room_call(&id, &scope()).await.unwrap();
    assert!(call.eligible);

    // The same call is not a control link's: the room's origin restricts it.
    assert_eq!(
        rt.resolve_guarded_as(
            &id,
            &ConsumeAuthority::ControlLink {
                routed_home: &|_| false
            },
            &expect(&call, LIVE),
            GuestOutcome::AllowOnce,
        )
        .await
        .unwrap_err(),
        ConsumeRefusal::NotEligible
    );

    let authority = ConsumeAuthority::RoomFallback {
        scope: &scope(),
        instance: call.instance,
    };
    rt.resolve_guarded_as(
        &id,
        &authority,
        &expect(&call, LIVE),
        GuestOutcome::AllowOnce,
    )
    .await
    .unwrap();
    let resolved = rx.await.unwrap();
    assert!(matches!(resolved.outcome, ApprovalOutcome::Once));
    assert_eq!(resolved.resolution, PermissionResolution::Policy);
    assert!(rt.snapshot_session().await.always_tools.is_empty());
    assert_eq!(
        rt.resolve_guarded_as(
            &id,
            &authority,
            &expect(&call, LIVE),
            GuestOutcome::AllowOnce
        )
        .await
        .unwrap_err(),
        ConsumeRefusal::Gone
    );
}

#[tokio::test]
async fn deny_runs_the_same_checks_as_allow() {
    let rt = runtime();
    let (id, mut rx) = pending(&rt, own_turn(), "Bash", ToolRisk::Elevated, false).await;
    let call = rt.room_call(&id, &scope()).await.unwrap();
    assert!(!call.eligible);
    let authority = ConsumeAuthority::RoomFallback {
        scope: &scope(),
        instance: call.instance,
    };
    assert_eq!(
        rt.resolve_guarded_as(&id, &authority, &expect(&call, LIVE), GuestOutcome::Deny)
            .await
            .unwrap_err(),
        ConsumeRefusal::NotEligible
    );
    assert!(matches!(
        rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(rt.rejected_count(), 0);
}

#[tokio::test]
async fn tainted_other_room_and_other_session_calls_are_not_the_fallbacks_to_decide() {
    let rt = runtime();
    let other_room = ApprovalSource::Room {
        conversation_id: "c".into(),
        principal: RoomPrincipal::new(&"b".repeat(64)).unwrap(),
    };
    let remote = ApprovalSource::RemotePeer {
        conversation_id: "c".into(),
        peer_id: crate::domain::models::PeerId::from_public_key(&[4; 32]).unwrap(),
        principal: None,
    };
    let cases = [
        ("tainted", own_turn(), ToolRisk::Standard, true),
        ("another room", other_room, ToolRisk::Standard, false),
        ("a remote peer", remote, ToolRisk::Standard, false),
        ("blocked", own_turn(), ToolRisk::Blocked, false),
    ];
    for (what, source, risk, tainted) in cases {
        let (id, mut rx) = pending(&rt, source, "Write", risk, tainted).await;
        let call = rt.room_call(&id, &scope()).await.unwrap();
        assert!(!call.eligible, "{what}");
        let authority = ConsumeAuthority::RoomFallback {
            scope: &scope(),
            instance: call.instance,
        };
        for outcome in [GuestOutcome::AllowOnce, GuestOutcome::Deny] {
            assert_eq!(
                rt.resolve_guarded_as(&id, &authority, &expect(&call, LIVE), outcome)
                    .await
                    .unwrap_err(),
                ConsumeRefusal::NotEligible,
                "{what}"
            );
        }
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }
    // A call of a session the scope does not name is not even shown.
    let elsewhere = ApprovalSource::ForegroundTurn {
        conversation_id: "x".into(),
    };
    let (id, _rx) = pending(&rt, elsewhere, "Write", ToolRisk::Standard, false).await;
    assert!(rt.room_call(&id, &scope()).await.is_none());
}

#[tokio::test]
async fn a_replacement_under_the_same_fingerprint_is_another_occurrence() {
    let rt = runtime();
    let (first, _rx_first) = pending(&rt, from_room(), "Write", ToolRisk::Standard, false).await;
    let offered = rt.room_call(&first, &scope()).await.unwrap();
    let (second, mut rx_second) =
        pending(&rt, from_room(), "Write", ToolRisk::Standard, false).await;
    let replacement = rt.room_call(&second, &scope()).await.unwrap();
    // Same call, same fingerprint: only the occurrence tells them apart.
    assert_eq!(offered.fp, replacement.fp);
    assert_ne!(offered.instance, replacement.instance);

    let stale = ConsumeAuthority::RoomFallback {
        scope: &scope(),
        instance: offered.instance,
    };
    assert_eq!(
        rt.resolve_guarded_as(
            &second,
            &stale,
            &expect(&replacement, LIVE),
            GuestOutcome::AllowOnce
        )
        .await
        .unwrap_err(),
        ConsumeRefusal::Changed
    );
    assert!(matches!(
        rx_second.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn a_fenced_authority_consumes_nothing_and_the_local_writer_still_decides() {
    let rt = runtime();
    let (id, rx) = pending(&rt, from_room(), "Write", ToolRisk::Standard, false).await;
    let call = rt.room_call(&id, &scope()).await.unwrap();
    let authority = ConsumeAuthority::RoomFallback {
        scope: &scope(),
        instance: call.instance,
    };
    assert_eq!(
        rt.resolve_guarded_as(
            &id,
            &authority,
            &expect(&call, FENCED),
            GuestOutcome::AllowOnce
        )
        .await
        .unwrap_err(),
        ConsumeRefusal::Fenced
    );
    assert!(
        rt.resolve(&id, ApprovalOutcome::Once, PermissionResolution::Operator)
            .await
    );
    assert_eq!(rx.await.unwrap().resolution, PermissionResolution::Operator);
}

#[tokio::test]
async fn a_session_whose_approvals_stay_home_is_not_decided_by_a_control_link() {
    let rt = runtime();
    let (id, mut rx) = pending(&rt, own_turn(), "Write", ToolRisk::Standard, false).await;
    let view = rt.guest_view(&id).await.unwrap();
    assert!(view.eligible);
    let expect = GuestExpect {
        fp: view.fp,
        risk: view.review.risk,
        fence_live: LIVE,
    };
    let home = |conversation: &str| conversation == "c";
    assert_eq!(
        rt.resolve_guarded_as(
            &id,
            &ConsumeAuthority::ControlLink { routed_home: &home },
            &expect,
            GuestOutcome::AllowOnce,
        )
        .await
        .unwrap_err(),
        ConsumeRefusal::NotEligible
    );
    assert!(matches!(
        rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    // Control: the unrouted path is S4's, unchanged.
    rt.resolve_guarded(&id, &expect, GuestOutcome::AllowOnce)
        .await
        .unwrap();
}
