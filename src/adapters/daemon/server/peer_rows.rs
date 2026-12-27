use super::{
    AttachMode, AttachServer, ConnRegistry, ConnectionTier, DaemonFrame, PeerRowMutation,
    commit_peer_rows,
};
use crate::adapters::daemon::response_modes::{
    DRAFT_INTERRUPTED_NOTICE, DraftPhase, PendingDraftController, rap_one_way_notice,
};
use crate::domain::models::{
    AgentId, ChatMessage, Conversation, InteractionPolicySnapshot, ItemAddress, MessageRole,
    PeerId, PeerRowControl, PeerRowOperation, PeerRowStage, ReceivedSelection, ResponseMode,
    SelectionSummary, StopReason, StorySummary, StreamChunk, generate_message_id,
};
#[cfg(feature = "a2a")]
use crate::domain::models::{SemanticMessageType, carries_story_list, story_summary};
use std::sync::Arc;
use tokio::sync::mpsc;

/// A refused peer-row save that may still have left the new rows visible on disk (partial or
/// unprovable publication): the caller keeps its rows, reports the failure and fans out nothing.
fn persisted_despite(error: &crate::domain::errors::StorageError) -> bool {
    use crate::domain::errors::StorageError;
    matches!(
        error,
        StorageError::PartialCommit(_) | StorageError::Indeterminate(_)
    )
}

/// Undo an applied mutation batch after a refused save, unless the batch may be on disk.
pub(super) fn rollback_unless_persisted(
    error: &crate::domain::errors::StorageError,
    conversation: &mut Conversation,
    undo: Vec<super::PeerRowUndo>,
    revision: u64,
) {
    if !persisted_despite(error) {
        super::rollback_peer_rows(conversation, undo, revision);
    }
}

/// Put the cleared peer rows (messages and controls) back after a refused save, unless the
/// clearing may be on disk.
pub(super) fn restore_unless_persisted(
    error: &crate::domain::errors::StorageError,
    conversation: &mut Conversation,
    cleared: (
        Vec<ChatMessage>,
        std::collections::BTreeMap<String, PeerRowControl>,
    ),
    revision: u64,
) {
    if !persisted_despite(error) {
        (conversation.messages, conversation.peer_row_controls) = cleared;
        conversation.peer_row_revision = revision;
    }
}

/// Story 19.23 D6: the card's selection sentence names the final header label,
/// sanitized once here at the render boundary.
#[allow(clippy::too_many_arguments)]
pub(super) fn peer_row_control(
    node_id: &AgentId,
    item_address: Option<ItemAddress>,
    stories: Option<StorySummary>,
    selected_for: Option<&ReceivedSelection>,
    provenance: &InteractionPolicySnapshot,
    fallback_label: &str,
    stage: PeerRowStage,
    node_resolvable: bool,
) -> PeerRowControl {
    let sender_label = provenance.sender_label.as_deref().unwrap_or(fallback_label);
    let sender_label = crate::domain::services::transparency::sanitize_disclosable(
        sender_label,
        sender_label.len(),
    );
    let selected_for =
        selected_for.map(|selection| SelectionSummary::new(&sender_label, selection));
    PeerRowControl {
        node_id: node_id.as_str().to_owned(),
        item_address,
        stories,
        status: None,
        retro: None,
        selected_for,
        message_type: provenance.message_type,
        sender_label,
        stage,
        node_resolvable,
    }
}

pub(super) struct PeerItemContext {
    pub(super) address: ItemAddress,
    pub(super) alias: Option<String>,
    pub(super) stories: Option<StorySummary>,
    pub(super) status: Option<crate::domain::models::StatusPreview>,
    /// Story 19.25 D1: retro preview fixed once at request arrival.
    pub(super) retro: Option<crate::domain::models::RetroPreview>,
    /// Raw ingested selection; the card sentence is built from the final label.
    pub(super) selected_for: Option<ReceivedSelection>,
}

pub(super) async fn snapshot_peer_row_controls(
    conversation: &Conversation,
    pending_drafts: &PendingDraftController,
) -> std::collections::BTreeMap<String, PeerRowControl> {
    if conversation.peer_row_controls.is_empty() {
        return std::collections::BTreeMap::new();
    }
    let mut controls = std::collections::BTreeMap::new();
    for message in &conversation.messages {
        let Some(stored) = conversation.peer_row_controls.get(&message.id) else {
            continue;
        };
        let mut control = stored.clone();
        let phase = pending_drafts.phase(&control.node_id).await;
        control.node_resolvable = match (control.stage, phase) {
            (PeerRowStage::AwaitingOperator | PeerRowStage::Ready, Some(DraftPhase::Ready))
            | (PeerRowStage::Drafting, Some(DraftPhase::Drafting)) => true,
            (PeerRowStage::AwaitingOperator | PeerRowStage::Ready, None) => {
                control.item_address.is_none()
            }
            _ => false,
        };
        controls.insert(message.id.clone(), control);
    }
    controls
}

pub(super) fn rap_rooted_peer(node: &AgentId) -> Option<PeerId> {
    PeerId::parse(node.as_str().split('/').next()?).ok()
}

impl ConnRegistry {
    /// Fan a committed peer-row operation to trusted-local attachments. Only the writer is sent
    /// the row's control: it names a local agent (`control.nodeId`) and carries the card's
    /// actions, which a read-only mirror can neither name nor act on. The mirror is sent the
    /// same row without it.
    pub(super) fn fanout_peer_row(&self, frame: &DaemonFrame) -> Vec<u64> {
        let mut dead = Vec::new();
        let redacted = redact_control(frame);
        for conn in self
            .conns
            .iter()
            .filter(|conn| conn.tier == ConnectionTier::TrustedLocal)
        {
            let sent = if conn.mode == AttachMode::ReadWrite {
                frame
            } else {
                redacted.as_ref().unwrap_or(frame)
            };
            match conn.tx.try_send(sent.clone()) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_))
                | Err(mpsc::error::TrySendError::Closed(_)) => dead.push(conn.id),
            }
        }
        dead
    }
}

/// `frame` without the control of its row, when it has one.
fn redact_control(frame: &DaemonFrame) -> Option<DaemonFrame> {
    let DaemonFrame::PeerRowOperation(operation) = frame else {
        return None;
    };
    match operation.as_ref() {
        PeerRowOperation::Upsert {
            revision,
            message,
            control: Some(_),
        } => Some(DaemonFrame::PeerRowOperation(Arc::new(
            PeerRowOperation::Upsert {
                revision: *revision,
                message: message.clone(),
                control: None,
            },
        ))),
        _ => None,
    }
}

impl AttachServer {
    pub(super) async fn item_context_for_node(
        &self,
        node_id: &AgentId,
        level: crate::domain::models::StatusDisclosure,
        prepare_retro: bool,
    ) -> Option<PeerItemContext> {
        #[cfg(feature = "a2a")]
        {
            let reader = self.room_journal_reader.as_ref()?;
            let entries = match reader.load_entries().await {
                Ok(entries) => entries,
                Err(error) => {
                    tracing::warn!(%error, node = %node_id, "loading journal for peer-row target failed");
                    return None;
                }
            };
            let projection =
                crate::adapters::policy::JournalRecipientItemProjection::from_entries(&entries);
            crate::adapters::a2a::exec::recipient_item_for_node(&projection, node_id).map(|item| {
                PeerItemContext {
                    stories: carries_story_list(item.message_type)
                        .then(|| {
                            item.stories
                                .as_ref()
                                .map(|list| StorySummary(story_summary(list)))
                        })
                        .flatten(),
                    status: (item.message_type == SemanticMessageType::StatusRequest).then(|| {
                        crate::domain::models::StatusPreview::new(
                            level,
                            &crate::domain::models::held_stories(
                                projection.snapshot().items.values(),
                            ),
                        )
                    }),
                    retro: (prepare_retro
                        && item.message_type == SemanticMessageType::RetroRequest)
                        .then(|| {
                            crate::domain::models::RetroContribution::compose(
                                &entries,
                                &item.address,
                            )
                        }),
                    address: item.address,
                    alias: item.alias,
                    selected_for: item.selected_for,
                }
            })
        }
        #[cfg(not(feature = "a2a"))]
        {
            let _ = (node_id, level, prepare_retro);
            None
        }
    }
    /// Story 19.20: process-owned drafts cannot resume after daemon restart.
    pub(super) async fn settle_interrupted_drafts(&self) -> Result<(), String> {
        let candidates = {
            let conversation = self.conversation.lock().await;
            conversation
                .messages
                .iter()
                .filter_map(|message| {
                    let control = conversation.peer_row_controls.get(&message.id)?;
                    (control.stage == PeerRowStage::Drafting)
                        .then(|| (message.clone(), control.clone()))
                })
                .collect::<Vec<_>>()
        };
        let mut mutations = Vec::with_capacity(candidates.len());
        for (mut message, mut control) in candidates {
            if self.pending_drafts.phase(&control.node_id).await.is_some() {
                continue;
            }
            let node = AgentId::from_validated(&control.node_id);
            message.content = if rap_rooted_peer(&node).is_some() {
                rap_one_way_notice(ResponseMode::NotifyAndDraft)
            } else {
                DRAFT_INTERRUPTED_NOTICE.to_owned()
            };
            control.stage = PeerRowStage::Settled;
            control.node_resolvable = false;
            mutations.push(PeerRowMutation::Upsert {
                message,
                control: Some(control),
            });
        }
        if mutations.is_empty() {
            return Ok(());
        }
        commit_peer_rows(
            &self.peer_row_serial,
            &self.conversation,
            &self.registry,
            self.core.storage.as_ref(),
            mutations,
        )
        .await
    }

    pub(super) async fn collect_peer_chunk(&self, node: &Arc<AgentId>, chunk: &StreamChunk) {
        use crate::domain::models::{ToolCallInfo, ToolResultInfo};
        match chunk {
            StreamChunk::TurnComplete {
                stop_reason,
                explicit_terminal,
            } if *stop_reason != StopReason::ToolUse => {
                self.finish_peer_buffer(
                    node,
                    &stop_reason.clone().when_explicit(*explicit_terminal),
                )
                .await;
                return;
            }
            StreamChunk::Error { content } => {
                self.finish_peer_buffer(node, &StopReason::Cancelled).await;
                if !content.is_empty() {
                    let notice = ChatMessage {
                        id: generate_message_id(),
                        role: MessageRole::System,
                        content: format!("Peer turn failed: {content}"),
                        created_at: crate::domain::models::session_meta::now_unix(),
                        synthetic: true,
                        ..Default::default()
                    };
                    if let Err(error) = commit_peer_rows(
                        &self.peer_row_serial,
                        &self.conversation,
                        &self.registry,
                        self.core.storage.as_ref(),
                        vec![PeerRowMutation::Upsert {
                            message: notice,
                            control: None,
                        }],
                    )
                    .await
                    {
                        tracing::warn!(%error, "persisting peer stream error notice failed");
                    }
                }
                return;
            }
            _ => {}
        }
        let mut buffers = self.peer_assistant_buffers.lock().await;
        match chunk {
            StreamChunk::Text { content, .. } => {
                buffers
                    .entry(node.clone())
                    .or_default()
                    .text
                    .push_str(content);
            }
            StreamChunk::ToolUse { id, name, input } => {
                buffers
                    .entry(node.clone())
                    .or_default()
                    .tools
                    .push(ToolCallInfo {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                        result: None,
                        started_at_ms: None,
                        completed_at_ms: None,
                        status: None,
                        provider_id: None,
                    });
            }
            StreamChunk::ToolResult {
                id,
                content,
                is_error,
                diff,
                operator_private,
                // Peer rows carry no result images (Story 20.1d4a T2).
                ..
            } => {
                let buffer = buffers.entry(node.clone()).or_default();
                if let Some(tool) = buffer.tools.iter_mut().find(|tool| tool.id == *id) {
                    tool.result = Some(ToolResultInfo {
                        content: content.clone(),
                        is_error: *is_error,
                        diff: diff.clone(),
                        images: Vec::new(),
                    });
                } else if !*operator_private {
                    // Retain unexpected result evidence without inventing a call.
                    buffer.text.push_str(content);
                }
            }
            _ => {}
        }
    }

    pub(super) async fn finish_peer_buffer(&self, node: &Arc<AgentId>, stop_reason: &StopReason) {
        let Some(mut buffer) = self.peer_assistant_buffers.lock().await.remove(node) else {
            return;
        };
        if *stop_reason == StopReason::Cancelled {
            // A cancelled peer turn is not an answer; tool evidence remains visible.
            buffer.text.clear();
        }
        if buffer.text.is_empty() && buffer.tools.is_empty() {
            return;
        }
        let message = ChatMessage {
            id: generate_message_id(),
            role: if *stop_reason == StopReason::Cancelled {
                MessageRole::System
            } else {
                MessageRole::Assistant
            },
            content: buffer.text,
            tool_calls: buffer.tools,
            stop_reason: Some(stop_reason.clone()),
            authorship: crate::domain::models::Authorship::AgentComposed,
            send_authorization: crate::domain::models::SendAuthorization::Unknown,
            history_source: crate::domain::models::HistorySource::PeerDisplay,
            created_at: crate::domain::models::session_meta::now_unix(),
            ..Default::default()
        };
        if let Err(error) = commit_peer_rows(
            &self.peer_row_serial,
            &self.conversation,
            &self.registry,
            self.core.storage.as_ref(),
            vec![PeerRowMutation::Upsert {
                message,
                control: None,
            }],
        )
        .await
        {
            tracing::warn!(%error, "persisting peer turn display failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        peer_row_control,
        tests::{
            RecordingJournal, attach_with_proof, journaled_server, mock_core,
            mock_core_with_storage, test_signer,
        },
    };
    use super::*;
    use crate::adapters::daemon::protocol::{
        AttachMode, ClientFrame, ConnectionTier, DaemonFrame, read_frame, write_frame,
    };
    use crate::domain::models::{
        Authorship, ChatMessage, ItemAddress, ItemId, MessageRole, RoomEvent, SendAuthorization,
    };
    use crate::domain::ports::RoomJournal;
    use std::sync::Arc;
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::{Mutex, mpsc};
    use tokio_util::sync::CancellationToken;
    /// Story 19.23 D6: the card sentence names the final, sanitized header label.
    #[test]
    fn story19_23_card_selection_names_final_sanitized_label() {
        use crate::domain::models::StoryKey;
        use crate::domain::services::transparency::sanitize_disclosable;
        let node = AgentId::from_validated("selection-node");
        let one = ReceivedSelection::Listed {
            stories: vec![StoryKey::parse("S7-06").unwrap()],
        };
        let alias_only = peer_row_control(
            &node,
            None,
            None,
            Some(&one),
            &Default::default(),
            "nina",
            PeerRowStage::AwaitingOperator,
            true,
        );
        assert_eq!(
            alias_only.selected_for.unwrap().0,
            "nina selected you for story S7-06"
        );
        let hostile = "pin\u{1b}[2Jned\nlabel";
        let provenance = InteractionPolicySnapshot {
            sender_label: Some(hostile.to_owned()),
            ..Default::default()
        };
        let control = peer_row_control(
            &node,
            None,
            None,
            Some(&one),
            &provenance,
            "alias",
            PeerRowStage::Drafting,
            true,
        );
        let line = control.selected_for.unwrap().0;
        let clean = sanitize_disclosable(hostile, hostile.len());
        assert_eq!(control.sender_label, clean);
        assert_eq!(line, format!("{clean} selected you for story S7-06"));
        assert!(
            !line.contains("alias") && !line.contains('\u{1b}') && !line.contains('\n'),
            "{line}"
        );
        let absent = peer_row_control(
            &node,
            None,
            None,
            None,
            &provenance,
            "alias",
            PeerRowStage::Settled,
            false,
        );
        assert_eq!(absent.selected_for, None);
    }
    /// Story 19.20 AC6: restart settles only controls without a process-owned phase.
    #[tokio::test]
    async fn story19_20_interrupted_draft_settles_on_real_run() {
        use crate::adapters::daemon::protocol::{RecipientAction, RecipientActionOutcome};
        use crate::adapters::daemon::response_modes::DRAFTING_PLACEHOLDER;
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            for case in ["a2a-item", "itemless", "rap", "live-phase", "awaiting"] {
                let tmp = tempfile::tempdir().unwrap();
                let (core, storage) = mock_core(tmp.path(), vec![]);
                let peer = PeerId::from_public_key(&[95; 32]).unwrap();
                let node = AgentId::from_validated(if case == "rap" {
                    format!("{peer}/draft")
                } else {
                    format!("interrupted-{case}")
                });
                let row_id = format!("peer-response-{node}");
                let linked = case == "a2a-item";
                let address = ItemAddress::from_a2a_ingress(peer, ItemId::from_replay("ri_restart"));
                let stage = if case == "awaiting" {
                    PeerRowStage::AwaitingOperator
                } else {
                    PeerRowStage::Drafting
                };
                let mut persisted = Conversation {
                    id: format!("story19-20-{case}"),
                    ..Default::default()
                };
                persisted.messages.push(ChatMessage {
                    id: row_id.clone(),
                    role: MessageRole::Assistant,
                    synthetic: true,
                    content: DRAFTING_PLACEHOLDER.into(),
                    ..Default::default()
                });
                persisted.peer_row_controls.insert(row_id.clone(), peer_row_control(
                    &node, linked.then(|| address.clone()), None, None, &Default::default(),
                    "remote", stage, true,
                ));
                storage.save_conversation(&persisted).await.unwrap();
                let conversation = Arc::new(Mutex::new(
                    storage.load_conversation(&persisted.id).await.unwrap().unwrap(),
                ));
                let (domain_tx, _) = mpsc::unbounded_channel();
                let journal = Arc::new(RecordingJournal::default());
                if linked {
                    journal.record_event(RoomEvent::RecipientItemReceived { stories: None, address: address.clone(),
                    selected_for: None,
                    task: "restart-task".into(),
                    alias: None,
                    message_type: crate::domain::models::SemanticMessageType::BugReport,
                    authorship: Authorship::Unknown,
                    send_authorization: SendAuthorization::Unknown,
                    content: "bug report".into(),
                    in_reply_to: None,
                    capability_hash: None,
                    reply_capability_matched: false, }).await.unwrap();
                }
                let base_events = journal.events.lock().await.len();
                let server = journaled_server(core, conversation, domain_tx, journal.clone());
                if case == "live-phase" {
                    assert!(server.pending_drafts.begin(node.as_str()).await);
                }
                let should_settle = !matches!(case, "live-phase" | "awaiting");
                let mut first_revision = None;
                for boot in 0..2 {
                    let socket = tmp.path().join(format!("restart-{boot}.sock"));
                    let listener = UnixListener::bind(&socket).unwrap();
                    let shutdown = CancellationToken::new();
                    let (_, domain_rx) = mpsc::unbounded_channel();
                    let service = {
                        let server = server.clone();
                        let shutdown = shutdown.clone();
                        tokio::spawn(async move {
                            server.run(listener, domain_rx, None, None, shutdown).await;
                        })
                    };
                    let mut client = UnixStream::connect(&socket).await.unwrap();
                    let ack = attach_with_proof(
                        &mut client, false, ConnectionTier::TrustedLocal, &test_signer(95),
                    ).await;
                    assert!(matches!(ack, Some(DaemonFrame::AttachAck {
                        granted_mode: AttachMode::ReadWrite, ..
                    })));
                    let reloaded = storage.load_conversation(&persisted.id).await.unwrap().unwrap();
                    let control = &reloaded.peer_row_controls[&row_id];
                    assert_eq!(control.stage, if should_settle { PeerRowStage::Settled } else { stage }, "{case}");
                    assert_eq!(control.node_resolvable, !should_settle, "{case}");
                    let expected = if !should_settle {
                        DRAFTING_PLACEHOLDER.to_owned()
                    } else if case == "rap" {
                        rap_one_way_notice(ResponseMode::NotifyAndDraft)
                    } else {
                        DRAFT_INTERRUPTED_NOTICE.to_owned()
                    };
                    assert_eq!(reloaded.messages.len(), 1, "{case}");
                    assert_eq!(reloaded.messages[0].content, expected, "{case}");
                    if let Some(revision) = first_revision {
                        assert_eq!(reloaded.peer_row_revision, revision, "second run is idempotent");
                    }
                    first_revision = Some(reloaded.peer_row_revision);
                    assert_eq!(journal.events.lock().await.len(), base_events, "empty restart journal delta");
                    assert!(server.inbound_results.lock().await.is_empty());
                    assert_eq!(server.pending_drafts.phase(node.as_str()).await.is_some(), case == "live-phase");
                    if linked && boot == 1 {
                        write_frame(&mut client, &ClientFrame::ReplyToRecipientItem { item_id: "ri_restart".into(), text: "Direct reply after restart".into(), verdict: None }).await.unwrap();
                        loop {
                            if let Some(DaemonFrame::RecipientActionResult {
                                action: RecipientAction::Reply, outcome, ..
                            }) = read_frame::<_, DaemonFrame>(&mut client).await.unwrap() {
                                if cfg!(feature = "a2a") {
                                    assert!(matches!(outcome, RecipientActionOutcome::Applied { reply: Some(_) }));
                                } else {
                                    assert!(matches!(outcome, RecipientActionOutcome::Refused {
                                        error: crate::adapters::daemon::protocol::ProtocolError::Malformed(detail)
                                    } if detail == "`/team reply` needs the `a2a` feature; this build was compiled without it. Use a build that includes it."));
                                }
                                break;
                            }
                        }
                        if !cfg!(feature = "a2a") {
                            write_frame(&mut client, &ClientFrame::SetRecipientContext { item_id: "ri_restart".into(), selected: true }).await.unwrap();
                            loop {
                                if let Some(DaemonFrame::RecipientActionResult {
                                    action: RecipientAction::ContextSelect, outcome, ..
                                }) = read_frame::<_, DaemonFrame>(&mut client).await.unwrap() {
                                    assert!(matches!(outcome, RecipientActionOutcome::Refused {
                                        error: crate::adapters::daemon::protocol::ProtocolError::Malformed(detail)
                                    } if detail == "`/team context` needs the `a2a` feature; this build was compiled without it. Use a build that includes it."));
                                    break;
                                }
                            }
                        }
                        let events = journal.events.lock().await;
                        assert_eq!(events.len(), base_events + usize::from(cfg!(feature = "a2a")));
                        if cfg!(feature = "a2a") {
                            assert!(matches!(&events[base_events], RoomEvent::RecipientItemReplied { content, .. }
                                if content == "Direct reply after restart"));
                        }
                    }
                    // This fixture reuses the server across boots. Observe connection
                    // cleanup before restarting, so its old writer slot cannot race
                    // the next boot's ReadWrite attach.
                    write_frame(&mut client, &ClientFrame::Detach).await.unwrap();
                    while read_frame::<_, DaemonFrame>(&mut client).await.unwrap().is_some() {}
                    shutdown.cancel();
                    drop(client);
                    service.await.unwrap();
                }
            }
        }).await.expect("interrupted draft restart cases complete");
    }

    /// Story 19.20 review: a refused settlement commit rolls back and the
    /// daemon still serves its attach socket (the row stays unsettled).
    #[tokio::test]
    async fn story19_20_failed_settlement_still_serves_attach() {
        use crate::adapters::daemon::response_modes::DRAFTING_PLACEHOLDER;
        use crate::adapters::filesystem::FileSystemStorage;
        use crate::adapters::noop::NoOpMemory;
        use crate::domain::errors::StorageError;
        use crate::domain::ports::StoragePort;

        struct RefusingSaves(Arc<dyn StoragePort>);

        #[async_trait::async_trait]
        impl StoragePort for RefusingSaves {
            async fn read_snapshot(
                &self,
                _conversation_id: &str,
                _checkpoint: crate::domain::models::checkpoint::CheckpointId,
                _path: &std::path::Path,
            ) -> Result<Option<Vec<u8>>, StorageError> {
                Ok(None)
            }
            async fn save_conversation(&self, _conv: &Conversation) -> Result<(), StorageError> {
                Err(StorageError::IoError("disk full".into()))
            }
            async fn load_conversation(
                &self,
                id: &str,
            ) -> Result<Option<Conversation>, StorageError> {
                self.0.load_conversation(id).await
            }
            async fn list_conversations(
                &self,
            ) -> Result<Vec<crate::domain::models::ConversationSummary>, StorageError> {
                self.0.list_conversations().await
            }
        }

        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            let tmp = tempfile::tempdir().unwrap();
            let inner: Arc<dyn StoragePort> = Arc::new(FileSystemStorage::with_workspace_root(
                crate::infrastructure::paths::sessions_dir(tmp.path()),
                tmp.path().to_path_buf(),
            ));
            let node = AgentId::from_validated("interrupted-refused");
            let row_id = format!("peer-response-{node}");
            let mut persisted = Conversation {
                id: "story19-20-refused".into(),
                ..Default::default()
            };
            persisted.messages.push(ChatMessage {
                id: row_id.clone(),
                role: MessageRole::Assistant,
                synthetic: true,
                content: DRAFTING_PLACEHOLDER.into(),
                ..Default::default()
            });
            persisted.peer_row_controls.insert(
                row_id.clone(),
                peer_row_control(
                    &node,
                    None,
                    None,
                    None,
                    &Default::default(),
                    "remote",
                    PeerRowStage::Drafting,
                    true,
                ),
            );
            inner.save_conversation(&persisted).await.unwrap();
            let before = inner
                .load_conversation(&persisted.id)
                .await
                .unwrap()
                .unwrap();
            let (core, _) = mock_core_with_storage(
                tmp.path(),
                vec![],
                Arc::new(NoOpMemory),
                Arc::new(RefusingSaves(inner.clone())),
            );
            let conversation = Arc::new(Mutex::new(before.clone()));
            let (domain_tx, _) = mpsc::unbounded_channel();
            let server = journaled_server(
                core,
                conversation.clone(),
                domain_tx,
                Arc::new(RecordingJournal::default()),
            );
            let socket = tmp.path().join("refused.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let shutdown = CancellationToken::new();
            let (_, domain_rx) = mpsc::unbounded_channel();
            let service = {
                let server = server.clone();
                let shutdown = shutdown.clone();
                tokio::spawn(async move {
                    server.run(listener, domain_rx, None, None, shutdown).await;
                })
            };
            let mut client = UnixStream::connect(&socket).await.unwrap();
            let ack = attach_with_proof(
                &mut client,
                false,
                ConnectionTier::TrustedLocal,
                &test_signer(96),
            )
            .await;
            assert!(
                matches!(
                    ack,
                    Some(DaemonFrame::AttachAck {
                        granted_mode: AttachMode::ReadWrite,
                        ..
                    })
                ),
                "a refused settlement still serves attach"
            );
            {
                let live = conversation.lock().await;
                assert_eq!(
                    live.peer_row_controls[&row_id].stage,
                    PeerRowStage::Drafting
                );
                assert_eq!(live.messages[0].content, DRAFTING_PLACEHOLDER);
                assert_eq!(live.peer_row_revision, before.peer_row_revision);
            }
            let reloaded = inner
                .load_conversation(&persisted.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                reloaded.peer_row_controls[&row_id].stage,
                PeerRowStage::Drafting
            );
            shutdown.cancel();
            drop(client);
            service.await.unwrap();
        })
        .await
        .expect("refused settlement case completes");
    }
    /// D-24 AC2: a refused peer-row save rolls the rows back only when nothing persisted. A
    /// partial or unprovable publication keeps the rows the disk may already show, returns the
    /// failure and publishes nothing.
    #[tokio::test]
    async fn d24_a_partial_save_keeps_peer_rows_and_a_stale_one_rolls_them_back() {
        use super::super::ConnRegistry;
        use crate::domain::errors::StorageError;
        use crate::domain::ports::StoragePort;

        struct Refusing(fn() -> StorageError);

        #[async_trait::async_trait]
        impl StoragePort for Refusing {
            async fn save_conversation(&self, _conv: &Conversation) -> Result<(), StorageError> {
                Err((self.0)())
            }
            async fn load_conversation(
                &self,
                _id: &str,
            ) -> Result<Option<Conversation>, StorageError> {
                Ok(None)
            }
            async fn list_conversations(
                &self,
            ) -> Result<Vec<crate::domain::models::ConversationSummary>, StorageError> {
                Ok(vec![])
            }
            async fn read_snapshot(
                &self,
                _conversation_id: &str,
                _checkpoint: crate::domain::models::checkpoint::CheckpointId,
                _path: &std::path::Path,
            ) -> Result<Option<Vec<u8>>, StorageError> {
                Ok(None)
            }
        }

        let cases: [(fn() -> StorageError, bool); 3] = [
            (
                || StorageError::Stale("another writer was accepted".into()),
                false,
            ),
            (
                || StorageError::PartialCommit("effects pending".into()),
                true,
            ),
            (|| StorageError::Indeterminate("unprovable".into()), true),
        ];
        for (error, rows_stay) in cases {
            let conversation = Mutex::new(Conversation::default());
            let registry = Mutex::new(ConnRegistry::default());
            let serial = Mutex::new(());
            let row = ChatMessage {
                id: "peer-row-1".into(),
                role: MessageRole::Assistant,
                content: "from a peer".into(),
                ..Default::default()
            };
            let result = commit_peer_rows(
                &serial,
                &conversation,
                &registry,
                &Refusing(error),
                vec![PeerRowMutation::Upsert {
                    message: row,
                    control: None,
                }],
            )
            .await;
            assert!(
                result.is_err(),
                "the caller sees the failure and emits no durable success"
            );
            let live = conversation.lock().await;
            assert_eq!(
                live.messages.len(),
                usize::from(rows_stay),
                "rows_stay = {rows_stay}"
            );
            assert_eq!(live.peer_row_revision, u64::from(rows_stay));
        }
    }
}
