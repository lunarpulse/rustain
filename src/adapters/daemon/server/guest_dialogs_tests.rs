//! Story 26.4, S4a: the daemon hands its approvals and its questions to a bound guest-dialogs
//! host, through the real approval gate and the real turn event pump; unbound, it hands them
//! to nobody and a question is dropped as it always was.

use super::super::*;
use super::{GuestDialogs, GuestQuestion};
use crate::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity, NoOpStorage};
use crate::domain::errors::AdapterCompositionError;
use crate::domain::models::{AppConfig, PortDimension, ToolRisk};
use crate::domain::services::approval_runtime::{ApprovalRuntime, CancelReason};
use arc_swap::ArcSwap;

#[derive(Default)]
struct Recorder {
    seen: parking_lot::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl GuestDialogs for Recorder {
    async fn requested(&self, _: &Arc<ApprovalRuntime>, id: &crate::domain::models::RequestId) {
        self.seen.lock().push(format!("requested:{}", id.0));
    }
    async fn closed(&self, id: &crate::domain::models::RequestId) {
        self.seen.lock().push(format!("closed:{}", id.0));
    }
    async fn question(&self, question: GuestQuestion) {
        self.seen
            .lock()
            .push(format!("question:{}", question.tool_use_id));
        let _ = question.answer.send("taken".into());
    }
}

fn server(dir: &std::path::Path) -> Arc<AttachServer> {
    let core = Arc::new(crate::adapters::daemon::runtime::DaemonCore::new(
        dir.to_path_buf(),
        Arc::new(ArcSwap::from_pointee(AppConfig::default())),
        Arc::new(NoOpMemory),
        Arc::new(NoOpStorage),
        Arc::new(NoOpSecurity),
        Arc::new(NoOpPersona),
        Arc::new(crate::adapters::rap::PeerTopicStore::new()),
        Box::new(|| {
            Err(AdapterCompositionError::UnknownAdapter {
                port: PortDimension::Tools,
                name: "no runtime in a guest dialogs test".into(),
                available: vec![],
            })
        }),
    ));
    let (domain_tx, _domain_rx) = mpsc::unbounded_channel();
    AttachServer::new(
        core,
        Arc::new(Mutex::new(crate::domain::models::Conversation::default())),
        domain_tx,
    )
}

fn asked(
    tool_use_id: &str,
) -> (
    crate::domain::events::AppEvent,
    tokio::sync::oneshot::Receiver<String>,
) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    (
        crate::domain::events::AppEvent::AskUserQuestion {
            conversation_id: "c".into(),
            tool_use_id: tool_use_id.into(),
            question: "Which?".into(),
            choices: Vec::new(),
            response_tx: tx,
        },
        rx,
    )
}

async fn until(recorder: &Recorder, want: &str) {
    for _ in 0..100 {
        if recorder.seen.lock().iter().any(|seen| seen == want) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("never saw {want}: {:?}", recorder.seen.lock());
}

#[tokio::test]
async fn an_unbound_daemon_offers_a_question_to_nobody_and_drops_it_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let server = server(dir.path());
    let (event, rx) = asked("t1");
    server
        .pump_event(
            event,
            &mut super::super::assistant_turn::AssistantTurnBuffer::default(),
        )
        .await;
    assert!(rx.await.is_err(), "its answer channel was dropped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bound_host_is_told_of_each_approval_raised_and_decided_or_cancelled_and_each_question() {
    let dir = tempfile::tempdir().unwrap();
    let server = server(dir.path());
    let recorder = Arc::new(Recorder::default());
    assert!(server.bind_guest_dialogs(recorder.clone()));
    assert!(
        !server.bind_guest_dialogs(Arc::new(Recorder::default())),
        "bound once"
    );

    struct Persistence;
    #[async_trait::async_trait]
    impl crate::domain::ports::ApprovalPersistencePort for Persistence {
        async fn load(
            &self,
        ) -> Result<
            crate::domain::services::approval_runtime::SessionApprovalSet,
            crate::domain::errors::ApprovalPersistenceError,
        > {
            Ok(Default::default())
        }
        async fn save(
            &self,
            _: crate::domain::models::ApprovalScope,
        ) -> Result<(), crate::domain::errors::ApprovalPersistenceError> {
            Ok(())
        }
    }
    let runtime = ApprovalRuntime::new(64, Arc::new(Persistence));
    server.ensure_approval_gate(runtime.clone()).await;
    let source = || crate::domain::models::tool_call::ApprovalSource::ForegroundTurn {
        conversation_id: "c".into(),
    };
    let (first, _rx) = runtime
        .request(
            source(),
            "Write".into(),
            serde_json::json!({}),
            ToolRisk::Standard,
            None,
            None,
        )
        .await;
    let first = first.unwrap();
    until(&recorder, &format!("requested:{}", first.0)).await;
    runtime
        .resolve(
            &first,
            crate::domain::models::ApprovalOutcome::Once,
            crate::domain::models::PermissionResolution::Operator,
        )
        .await;
    until(&recorder, &format!("closed:{}", first.0)).await;

    let (second, _rx2) = runtime
        .request(
            source(),
            "Write".into(),
            serde_json::json!({}),
            ToolRisk::Standard,
            None,
            None,
        )
        .await;
    let second = second.unwrap();
    until(&recorder, &format!("requested:{}", second.0)).await;
    runtime.cancel_all(CancelReason::RuntimeShutdown).await;
    until(&recorder, &format!("closed:{}", second.0)).await;

    let (event, rx) = asked("t2");
    server
        .pump_event(
            event,
            &mut super::super::assistant_turn::AssistantTurnBuffer::default(),
        )
        .await;
    assert_eq!(rx.await.unwrap(), "taken");
    until(&recorder, "question:t2").await;
}
