//! Operator assistant-turn folding. The daemon is the sole persister of a
//! daemon-hosted conversation: attach clients fold forwarded chunks for their
//! view only, so the committed transcript, including operator-private provider
//! replay state (Story 20.1d1b), is written here.
//!
//! Story 20.1d4a T2: every provider response is committed as its own assistant
//! message, with its visible text, reasoning, tool calls (by the provider's
//! ids), replay items and one response span, so a restarted daemon rebuilds
//! the history the turn loop sent in-turn. Results attach to their call when
//! they arrive and are saved at once.
use super::*;
use crate::domain::models::{
    ProviderReplayItem, ResponseSpanBuilder, ToolCallInfo, ToolResultInfo, WriteDiffState,
};

use crate::domain::services::turn_reply::TurnReplyFold;

pub(super) const CHANNEL_TURN_EMPTY_REPLY: &str = "(The agent finished without a text reply.)";
pub(super) const CHANNEL_TURN_INCOMPLETE_REPLY: &str =
    "(The agent stopped before finishing this reply.)";

pub(super) struct PendingChannelReply {
    pub tx: tokio::sync::oneshot::Sender<String>,
    pub fold: TurnReplyFold,
}

/// The current provider response and the ids committed earlier in this turn.
#[derive(Default)]
pub(super) struct AssistantTurnBuffer {
    span: ResponseSpanBuilder,
    calls: Vec<ToolCallInfo>,
    replay: Vec<ProviderReplayItem>,
    committed: Vec<String>,
    /// A delegated worker answered in this operator turn (Story 26.11): every row the turn
    /// commits carries [`ContentBlockType::OperatorPrivateTurn`].
    private: bool,
}

impl AssistantTurnBuffer {
    fn clear(&mut self) {
        self.span = ResponseSpanBuilder::default();
        self.calls.clear();
        self.replay.clear();
    }

    pub(super) fn is_empty(&self) -> bool {
        self.span.is_empty()
            && self.calls.is_empty()
            && self.replay.is_empty()
            && self.committed.is_empty()
    }

    fn call(&mut self, id: &str, name: &str, input: &serde_json::Value) {
        self.calls.push(ToolCallInfo {
            id: id.to_owned(),
            name: name.to_owned(),
            input: input.clone(),
            result: None,
            started_at_ms: None,
            completed_at_ms: None,
            status: None,
            provider_id: Some(id.to_owned()),
        });
        self.span.call();
    }
}

impl AttachServer {
    /// One event from the operator turn's bus: a hook repair request (Story 23.2b, 2br) is the
    /// history owner's own business and consumes its acknowledgement; everything else is the
    /// ordinary fold-and-fan-out.
    pub(super) async fn pump_event(&self, event: AppEvent, turn: &mut AssistantTurnBuffer) {
        match event {
            AppEvent::HookRepair { feedback, ack, .. } => {
                self.fold_hook_repair(turn, feedback, ack).await;
            }
            // A question has no card in the daemon: a guest link may be offered it, and
            // without one the answer channel drops as it always did.
            AppEvent::AskUserQuestion {
                tool_use_id,
                question,
                choices,
                response_tx,
                ..
            } => {
                self.guest_question(super::guest_dialogs::GuestQuestion {
                    tool_use_id,
                    question,
                    choices,
                    answer: response_tx,
                })
                .await;
            }
            other => self.handle_bus_event(&other, turn).await,
        }
    }

    /// Fold the response so far and the labelled, untrusted check report into the stored
    /// conversation, durably, then acknowledge. A failed save leaves no feedback row and tells the
    /// producer, which then makes no repair request. A request whose turn was stopped (the
    /// producer dropped its receiver) folds nothing.
    async fn fold_hook_repair(
        &self,
        turn: &mut AssistantTurnBuffer,
        feedback: String,
        ack: crate::domain::models::hooks::RepairAck,
    ) {
        if ack.is_closed() {
            return;
        }
        self.commit_assistant_turn(turn, &StopReason::EndTurn).await;
        turn.clear();
        let mut conversation = self.conversation.lock().await;
        conversation.messages.push(ChatMessage {
            id: generate_message_id(),
            role: MessageRole::User,
            content: feedback,
            created_at: crate::domain::models::session_meta::now_unix(),
            synthetic: true,
            ..Default::default()
        });
        conversation.updated_at = crate::domain::models::session_meta::now_unix();
        let saved = self
            .core
            .storage
            .save_conversation(&conversation)
            .await
            .map_err(|_| ());
        if saved.is_err() {
            conversation.messages.pop();
        } else {
            // Told to every attached client through the ordinary notice fan-out (no new frame).
            let notice = AppEvent::SystemNotice {
                conversation_id: None,
                level: crate::domain::models::NoticeLevel::Advisory,
                message: "The end-of-turn check did not pass: asking the agent to repair it once (the check's report is in the history as a labelled, untrusted entry).".to_owned(),
            };
            drop(conversation);
            self.handle_bus_event(&notice, turn).await;
            let _ = ack.send(saved);
            return;
        }
        drop(conversation);
        let _ = ack.send(saved);
    }

    /// Drain the events sent before the driver joined, then settle this turn.
    pub(super) async fn finish_operator_fence(
        &self,
        domain_rx: &mut mpsc::UnboundedReceiver<AppEvent>,
        turn: &mut AssistantTurnBuffer,
    ) {
        let queued = domain_rx.len();
        for _ in 0..queued {
            if let Some(event) = domain_rx.recv().await {
                self.pump_event(event, turn).await;
            }
        }
        if !turn.is_empty() {
            self.fold_operator_chunk(&StreamChunk::inferred_terminal(StopReason::Cancelled), turn)
                .await;
        }
        if let Some(reply) = self.pending_channel_response_tx.lock().await.take() {
            let text = reply.fold.into_string();
            let result = if text.is_empty() {
                CHANNEL_TURN_FAILED_REPLY.to_owned()
            } else {
                format!("{text}\n\n{CHANNEL_TURN_INCOMPLETE_REPLY}")
            };
            let _ = reply.tx.send(result);
        }
    }

    /// Fold one operator provider chunk into the open turn. Returns `true` for an
    /// operator-private chunk, which is retained here and never fanned out.
    pub(super) async fn fold_operator_chunk(
        &self,
        chunk: &StreamChunk,
        turn: &mut AssistantTurnBuffer,
    ) -> bool {
        self.registry.lock().await.observe_turn_chunk(chunk);
        if let Some(reply) = self.pending_channel_response_tx.lock().await.as_mut() {
            reply.fold.push(chunk);
        }
        if let StreamChunk::ProviderReplay { item } = chunk {
            self.operator_turn_active.store(true, Ordering::Release);
            turn.replay.push(item.clone());
            turn.span.replay();
            return true;
        }
        if chunk.is_operator_private() {
            self.retain_operator_private_chunk(chunk, turn).await;
            self.operator_turn_active.store(true, Ordering::Release);
            return true;
        }
        match chunk {
            StreamChunk::Text { content, .. } => {
                self.operator_turn_active.store(true, Ordering::Release);
                turn.span.text(content);
            }
            StreamChunk::Thinking { content, .. } => {
                turn.span.reasoning(content);
            }
            StreamChunk::TurnComplete {
                stop_reason,
                explicit_terminal,
            } => {
                self.operator_turn_active.store(false, Ordering::Release);
                // An inferred terminal is never a committed answer.
                let stop_reason = &stop_reason.clone().when_explicit(*explicit_terminal);
                if *stop_reason == StopReason::Cancelled {
                    // A cancelled turn has no committed assistant answer. In
                    // particular, an aborted inbound turn can have already
                    // streamed text, which must not become the prefix of the
                    // next turn's answer. Responses already committed keep
                    // their calls and results; an interrupted proposal call
                    // stays as unanswered audit evidence.
                    self.retain_interrupted_proposals(turn).await;
                    turn.clear();
                } else {
                    self.commit_assistant_turn(turn, stop_reason).await;
                    turn.clear();
                }
                self.mark_private_turn(turn).await;
                if *stop_reason != StopReason::ToolUse {
                    // The operator turn is over: its results have all arrived.
                    turn.committed.clear();
                    turn.private = false;
                }
                if let Some(router) = &self.urgency_router {
                    let queued = router.idle_queue_snapshot().await;
                    let count = queued.len();
                    match self.surface_queued_interactions(queued).await {
                        Ok(()) => router.drain_idle_queue(count).await,
                        Err(error) => tracing::error!(
                            %error,
                            "failed to surface queued peer interactions; will retry at next idle"
                        ),
                    }
                }
            }
            StreamChunk::ToolUse { id, name, input } => {
                turn.call(id, name, input);
                self.operator_turn_active.store(true, Ordering::Release);
            }
            StreamChunk::ToolResult {
                id,
                content,
                is_error,
                diff,
                images,
                writer_only,
                ..
            } => {
                turn.private |= *writer_only;
                self.attach_tool_result(turn, id, content, *is_error, diff, images)
                    .await;
                self.mark_private_turn(turn).await;
                self.operator_turn_active.store(true, Ordering::Release);
            }
            _ => {}
        }
        false
    }

    /// Retain exact proposal evidence without folding its private arguments or
    /// result into the public prose transcript: the proposal call joins its
    /// own response, in emission order. Snapshots project these tools out; the
    /// stored conversation and model continuation remain complete.
    async fn retain_operator_private_chunk(
        &self,
        chunk: &StreamChunk,
        turn: &mut AssistantTurnBuffer,
    ) {
        match chunk {
            StreamChunk::ToolUse { id, name, input } => turn.call(id, name, input),
            StreamChunk::ToolResult {
                id,
                content,
                is_error,
                diff,
                images,
                ..
            } => {
                self.attach_tool_result(turn, id, content, *is_error, diff, images)
                    .await;
            }
            _ => {}
        }
    }

    /// An interrupted response's proposal calls stay in the stored history as
    /// unanswered audit evidence (Story 19.21b), one standalone message each as
    /// before 20.1d4a. Unanswered calls are never sent to the model.
    async fn retain_interrupted_proposals(&self, turn: &mut AssistantTurnBuffer) {
        let mut proposals = turn
            .calls
            .extract_if(.., |call| {
                call.name == crate::domain::models::team_proposal::TEAM_PROPOSAL_TOOL_NAME
            })
            .peekable();
        if proposals.peek().is_none() {
            return;
        }
        let mut conversation = self.conversation.lock().await;
        let now = crate::domain::models::session_meta::now_unix();
        conversation
            .messages
            .extend(proposals.map(|call| ChatMessage {
                id: generate_message_id(),
                role: MessageRole::Assistant,
                tool_calls: vec![call],
                created_at: now,
                ..Default::default()
            }));
        conversation.updated_at = now;
        if let Err(error) = self.core.storage.save_conversation(&conversation).await {
            tracing::warn!(%error, "persisting interrupted proposal evidence failed");
        }
    }

    /// Attach a result to the latest unanswered call with that provider id: in
    /// the open response, else in a message this operator turn committed, which
    /// is saved at once so a restart never separates them. A result that
    /// matches no such call is dropped, as before.
    async fn attach_tool_result(
        &self,
        turn: &mut AssistantTurnBuffer,
        id: &str,
        content: &str,
        is_error: bool,
        diff: &WriteDiffState,
        images: &[crate::domain::models::ImageAttachment],
    ) {
        let result = ToolResultInfo {
            content: content.to_owned(),
            is_error,
            images: images.to_vec(),
            diff: diff.clone(),
        };
        let unanswered = |call: &&mut ToolCallInfo| call.wire_id() == id && call.result.is_none();
        if let Some(call) = turn.calls.iter_mut().rev().find(unanswered) {
            call.result = Some(result);
            return;
        }
        let mut conversation = self.conversation.lock().await;
        let Some(call) = conversation
            .messages
            .iter_mut()
            .rev()
            .filter(|message| turn.committed.contains(&message.id))
            .flat_map(|message| message.tool_calls.iter_mut().rev())
            .find(unanswered)
        else {
            return;
        };
        call.result = Some(result);
        conversation.updated_at = crate::domain::models::session_meta::now_unix();
        if let Err(error) = self.core.storage.save_conversation(&conversation).await {
            tracing::warn!(%error, "persisting a tool result failed");
        }
    }

    /// Mark every row this turn has committed as the writer's alone once a worker has answered
    /// in it, and save when a row changed (a restart keeps the marking).
    async fn mark_private_turn(&self, turn: &AssistantTurnBuffer) {
        if !turn.private {
            return;
        }
        let mut conversation = self.conversation.lock().await;
        let mut changed = false;
        for row in conversation
            .messages
            .iter_mut()
            .filter(|row| turn.committed.contains(&row.id))
        {
            if !row
                .content_blocks
                .contains(&ContentBlockType::OperatorPrivateTurn)
            {
                row.content_blocks
                    .push(ContentBlockType::OperatorPrivateTurn);
                changed = true;
            }
        }
        if changed && let Err(error) = self.core.storage.save_conversation(&conversation).await {
            tracing::warn!(%error, "persisting the private-turn marking failed");
        }
    }

    /// Commit one provider response without merging it with other responses.
    async fn commit_assistant_turn(
        &self,
        turn: &mut AssistantTurnBuffer,
        stop_reason: &StopReason,
    ) {
        if !(turn.span.is_empty() && turn.calls.is_empty() && turn.replay.is_empty()) {
            let span = turn.span.finish();
            let mut content_blocks = Vec::with_capacity(turn.replay.len() + 2);
            if let Some(reasoning) = &span.reasoning {
                content_blocks.push(ContentBlockType::Thinking(reasoning.clone()));
            }
            content_blocks.extend(turn.replay.drain(..).map(ContentBlockType::ProviderReplay));
            let content = span.text.clone();
            content_blocks.push(ContentBlockType::ResponseSpan(span));
            let id = generate_message_id();
            turn.committed.push(id.clone());
            let origin = *self.active_channel_origin.lock().await;
            let mut conv = self.conversation.lock().await;
            conv.messages.push(ChatMessage {
                id,
                role: MessageRole::Assistant,
                content,
                content_blocks,
                tool_calls: std::mem::take(&mut turn.calls),
                created_at: crate::domain::models::session_meta::now_unix(),
                token_count: None,
                stop_reason: Some(stop_reason.clone()),
                synthetic: false,
                images: vec![],
                origin,
                authorship: crate::domain::models::Authorship::HumanWritten,
                send_authorization: crate::domain::models::SendAuthorization::Unknown,
                retracted_at_ms: None,
                history_source: Default::default(),
            });
            let now = crate::domain::models::session_meta::now_unix();
            conv.updated_at = now;
            conv.last_response_at = Some(now);
            if let Err(e) = self.core.storage.save_conversation(&conv).await {
                tracing::warn!(error = %e, "daemon: persisting conversation after turn failed");
            }
        }
        if matches!(stop_reason, StopReason::EndTurn | StopReason::MaxTokens)
            && let Some(reply) = self.pending_channel_response_tx.lock().await.take()
        {
            let text = reply.fold.into_string();
            let _ = reply.tx.send(if text.is_empty() {
                CHANNEL_TURN_EMPTY_REPLY.to_owned()
            } else {
                text
            });
        }
    }
}

/// Record a denied-while-unattended action as a durable, visible, resumable
/// transcript message (AC6 #5). The on-attach render + summary is 12.2c.
pub(super) async fn record_blocked_action(
    conversation: &Arc<Mutex<Conversation>>,
    storage: &Arc<dyn crate::domain::ports::StoragePort>,
    tool: &str,
    history_source: crate::domain::models::HistorySource,
) {
    let mut conv = conversation.lock().await;
    conv.messages.push(ChatMessage {
        id: generate_message_id(),
        role: MessageRole::System,
        content: format!(
            "\u{23f8} Skipped: {tool} needed approval — no one was attached. Re-run or approve now."
        ),
        content_blocks: vec![],
        tool_calls: vec![],
        created_at: crate::domain::models::session_meta::now_unix(),
        token_count: None,
        stop_reason: None,
        synthetic: true,
        images: vec![],
        origin: ChannelKind::Terminal,
        authorship: crate::domain::models::Authorship::HumanWritten,
        send_authorization: crate::domain::models::SendAuthorization::Unknown,
        retracted_at_ms: None,
        history_source,
    });
    if let Err(e) = storage.save_conversation(&conv).await {
        tracing::warn!(error = %e, "daemon: persisting blocked-action record failed");
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::mock_core;
    use super::*;
    use crate::domain::models::{ImageAttachment, ResponseSpan, team_proposal};

    fn server(workspace: &std::path::Path) -> (Arc<AttachServer>, Arc<dyn StoragePort>) {
        let (core, storage) = mock_core(workspace, vec![]);
        let conversation = Arc::new(Mutex::new(Conversation {
            id: "buffer".into(),
            ..Default::default()
        }));
        let (domain_tx, _domain_rx) = tokio::sync::mpsc::unbounded_channel();
        (AttachServer::new(core, conversation, domain_tx), storage)
    }

    fn text(content: &str) -> StreamChunk {
        StreamChunk::Text {
            content: content.into(),
            parent_tool_use_id: None,
        }
    }

    fn tool_use(id: &str, name: &str) -> StreamChunk {
        StreamChunk::ToolUse {
            id: id.into(),
            name: name.into(),
            input: serde_json::json!({"id": id}),
        }
    }

    fn tool_result(id: &str, content: &str, images: Vec<ImageAttachment>) -> StreamChunk {
        StreamChunk::ToolResult {
            id: id.into(),
            content: content.into(),
            is_error: false,
            operator_private: false,
            writer_only: false,
            diff: WriteDiffState::NotAWrite,
            images,
        }
    }

    fn complete(stop_reason: StopReason) -> StreamChunk {
        StreamChunk::provider_terminal(stop_reason)
    }

    fn replay(marker: &str) -> StreamChunk {
        StreamChunk::ProviderReplay {
            item: ProviderReplayItem {
                provider: "p".into(),
                model: "m".into(),
                payload: Arc::new(serde_json::json!({ "m": marker })),
                scope: Some("s".into()),
            },
        }
    }

    async fn fold(server: &AttachServer, turn: &mut AssistantTurnBuffer, chunks: Vec<StreamChunk>) {
        for chunk in chunks {
            server.fold_operator_chunk(&chunk, turn).await;
        }
    }

    fn spans(message: &ChatMessage) -> Vec<&ResponseSpan> {
        message
            .content_blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlockType::ResponseSpan(span) => Some(span),
                _ => None,
            })
            .collect()
    }

    fn results(message: &ChatMessage) -> Vec<Option<String>> {
        message
            .tool_calls
            .iter()
            .map(|call| call.result.as_ref().map(|r| r.content.clone()))
            .collect()
    }

    /// The daemon's operator turn commits a reply only from the provider's own terminal: an
    /// inferred end of turn (whatever reason it carries) commits nothing and clears the buffer.
    #[tokio::test]
    async fn an_inferred_terminal_commits_no_assistant_message() {
        for reason in [StopReason::EndTurn, StopReason::MaxTokens] {
            let tmp = tempfile::tempdir().unwrap();
            let (server, _storage) = server(tmp.path());
            let mut turn = AssistantTurnBuffer::default();
            fold(
                &server,
                &mut turn,
                vec![
                    text("PARTIAL"),
                    StreamChunk::inferred_terminal(reason.clone()),
                ],
            )
            .await;
            assert!(turn.is_empty(), "{reason:?}");
            assert!(
                server.conversation.lock().await.messages.is_empty(),
                "{reason:?}: nothing is committed as a reply"
            );
        }
        let tmp = tempfile::tempdir().unwrap();
        let (server, _storage) = server(tmp.path());
        let mut turn = AssistantTurnBuffer::default();
        fold(
            &server,
            &mut turn,
            vec![text("DONE"), complete(StopReason::EndTurn)],
        )
        .await;
        assert_eq!(server.conversation.lock().await.messages.len(), 1);
    }

    /// Each provider response remains separate while the reply spans the turn.
    #[tokio::test]
    async fn each_response_commits_its_own_message_and_results_are_saved_on_arrival() {
        let tmp = tempfile::tempdir().unwrap();
        let (server, storage) = server(tmp.path());
        let (reply_tx, mut reply_rx) = tokio::sync::oneshot::channel();
        *server.pending_channel_response_tx.lock().await = Some(PendingChannelReply {
            tx: reply_tx,
            fold: TurnReplyFold::default(),
        });
        let image = ImageAttachment {
            media_type: "image/png".into(),
            data: "UE5H".into(),
        };
        let mut turn = AssistantTurnBuffer::default();
        fold(
            &server,
            &mut turn,
            vec![
                StreamChunk::Thinking {
                    content: "T".into(),
                    parent_tool_use_id: None,
                },
                text("V"),
                tool_use("A", "img"),
                tool_use("B", "echo"),
                replay("r1"),
                complete(StopReason::ToolUse),
                tool_result("B", "b", vec![]),
                tool_result("A", "a", vec![image.clone()]),
            ],
        )
        .await;
        assert!(matches!(
            reply_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        let saved = storage.load_conversation("buffer").await.unwrap().unwrap();
        assert_eq!(saved.messages.len(), 1);
        assert_eq!(
            results(&saved.messages[0]),
            vec![Some("a".into()), Some("b".into())],
            "results attached and saved as they arrived, before the next commit"
        );

        fold(
            &server,
            &mut turn,
            vec![
                tool_use("C", "echo"),
                complete(StopReason::ToolUse),
                tool_result("C", "c", vec![]),
                text("done"),
                complete(StopReason::EndTurn),
            ],
        )
        .await;
        assert_eq!(
            reply_rx.await.unwrap(),
            "V\n[tool use: img (id: A)]\n\n[tool use: echo (id: B)]\n\n[tool use: echo (id: C)]\ndone"
        );
        assert!(turn.is_empty());
        let conversation = server.conversation.lock().await;
        let rows = &conversation.messages;
        assert_eq!(rows.len(), 3, "one message per response");
        assert_eq!(rows[0].content, "V");
        assert_eq!(
            rows[0].content_blocks[0],
            ContentBlockType::Thinking("T".into())
        );
        assert_eq!(
            spans(&rows[0]),
            vec![&ResponseSpan {
                text: "V".into(),
                reasoning: Some("T".into()),
                tool_calls: 2,
                replay: 1,
                order: vec![
                    crate::domain::models::SpanSegment::Reasoning { bytes: 1 },
                    crate::domain::models::SpanSegment::Text { bytes: 1 },
                    crate::domain::models::SpanSegment::Call,
                    crate::domain::models::SpanSegment::Call,
                ],
            }]
        );
        let ids: Vec<_> = rows[0].tool_calls.iter().map(|c| c.wire_id()).collect();
        assert_eq!(ids, ["A", "B"]);
        assert_eq!(
            rows[0].tool_calls[0].result.as_ref().unwrap().images,
            vec![image]
        );
        assert_eq!(rows[1].content, "", "an empty-text response is kept");
        assert_eq!(spans(&rows[1])[0].tool_calls, 1);
        assert_eq!(results(&rows[1]), vec![Some("c".into())]);
        assert_eq!(rows[2].content, "done");
        assert!(rows.iter().all(|row| !row.content.contains("[tool")));
    }

    /// `Cancelled` discards only the open response; committed responses keep
    /// their calls and results.
    #[tokio::test]
    async fn cancel_discards_only_the_open_response() {
        let tmp = tempfile::tempdir().unwrap();
        let (server, _storage) = server(tmp.path());
        let mut turn = AssistantTurnBuffer::default();
        fold(
            &server,
            &mut turn,
            vec![
                tool_use("A", "echo"),
                complete(StopReason::ToolUse),
                tool_result("A", "a", vec![]),
                text("partial"),
                tool_use("B", "echo"),
                complete(StopReason::Cancelled),
            ],
        )
        .await;
        assert!(turn.is_empty());
        let conversation = server.conversation.lock().await;
        assert_eq!(conversation.messages.len(), 1);
        assert_eq!(results(&conversation.messages[0]), vec![Some("a".into())]);
    }

    /// An interrupted response's proposal call stays as unanswered audit
    /// evidence (19.21b); its other calls and text are discarded.
    #[tokio::test]
    async fn cancel_keeps_an_interrupted_proposal_call_unanswered() {
        let tmp = tempfile::tempdir().unwrap();
        let (server, _storage) = server(tmp.path());
        let mut turn = AssistantTurnBuffer::default();
        fold(
            &server,
            &mut turn,
            vec![
                text("partial"),
                tool_use("A", "echo"),
                tool_use("P", team_proposal::TEAM_PROPOSAL_TOOL_NAME),
                complete(StopReason::Cancelled),
            ],
        )
        .await;
        assert!(turn.is_empty());
        let conversation = server.conversation.lock().await;
        assert_eq!(conversation.messages.len(), 1);
        let row = &conversation.messages[0];
        let ids: Vec<_> = row.tool_calls.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["P"]);
        assert_eq!(results(row), vec![None]);
        assert!(row.content.is_empty() && spans(row).is_empty());
    }

    /// A recycled provider id attaches each result to its own response; a
    /// result that matches no call is dropped, as before.
    #[tokio::test]
    async fn a_recycled_id_attaches_per_response_and_an_unmatched_result_is_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let (server, _storage) = server(tmp.path());
        let mut turn = AssistantTurnBuffer::default();
        fold(
            &server,
            &mut turn,
            vec![
                tool_use("X", "echo"),
                complete(StopReason::ToolUse),
                tool_result("X", "first", vec![]),
                tool_use("X", "echo"),
                complete(StopReason::ToolUse),
                tool_result("X", "second", vec![]),
                tool_result("nobody", "dropped", vec![]),
                complete(StopReason::EndTurn),
            ],
        )
        .await;
        let conversation = server.conversation.lock().await;
        let rows = &conversation.messages;
        assert_eq!(rows.len(), 2);
        assert_eq!(results(&rows[0]), vec![Some("first".into())]);
        assert_eq!(results(&rows[1]), vec![Some("second".into())]);
        assert!(
            rows.iter()
                .all(|row| !serde_json::to_string(row).unwrap().contains("dropped"))
        );
    }

    /// Review RF-03: a result attaches only to a call this operator turn
    /// committed. An earlier turn's unanswered call and a peer display row
    /// appended while the tool ran keep no result, even with the same id.
    #[tokio::test]
    async fn a_result_attaches_only_to_this_turns_committed_calls() {
        let tmp = tempfile::tempdir().unwrap();
        let (server, _storage) = server(tmp.path());
        let mut turn = AssistantTurnBuffer::default();
        fold(
            &server,
            &mut turn,
            vec![
                tool_use("X", "echo"),
                tool_use("Y", "echo"),
                complete(StopReason::ToolUse),
                complete(StopReason::EndTurn),
                tool_use("X", "echo"),
                complete(StopReason::ToolUse),
            ],
        )
        .await;
        server.conversation.lock().await.messages.push(ChatMessage {
            id: "peer-row".into(),
            role: MessageRole::Assistant,
            tool_calls: vec![ToolCallInfo {
                id: "X".into(),
                name: "echo".into(),
                input: serde_json::json!({}),
                result: None,
                started_at_ms: None,
                completed_at_ms: None,
                status: None,
                provider_id: None,
            }],
            history_source: crate::domain::models::HistorySource::PeerDisplay,
            ..Default::default()
        });
        fold(
            &server,
            &mut turn,
            vec![
                tool_result("X", "mine", vec![]),
                tool_result("Y", "stray", vec![]),
                complete(StopReason::EndTurn),
            ],
        )
        .await;
        assert!(turn.is_empty());
        let conversation = server.conversation.lock().await;
        let rows = &conversation.messages;
        assert_eq!(rows.len(), 3);
        assert_eq!(results(&rows[0]), vec![None, None], "an earlier turn");
        assert_eq!(results(&rows[1]), vec![Some("mine".into())]);
        assert_eq!(results(&rows[2]), vec![None], "a peer row");
    }

    /// The proposal call is never fanned out, joins its own response in
    /// emission order, and every transcript projection drops it.
    #[tokio::test]
    async fn the_proposal_call_joins_its_own_response_and_stays_private() {
        let tmp = tempfile::tempdir().unwrap();
        let (server, _storage) = server(tmp.path());
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        *server.pending_channel_response_tx.lock().await = Some(PendingChannelReply {
            tx: reply_tx,
            fold: TurnReplyFold::default(),
        });
        let mut turn = AssistantTurnBuffer::default();
        let proposal = tool_use("P", team_proposal::TEAM_PROPOSAL_TOOL_NAME);
        assert!(
            !server
                .fold_operator_chunk(&tool_use("A", "echo"), &mut turn)
                .await
        );
        assert!(
            server.fold_operator_chunk(&proposal, &mut turn).await,
            "never fanned out"
        );
        let mut private = tool_result("P", "proposal shown", vec![]);
        if let StreamChunk::ToolResult {
            operator_private, ..
        } = &mut private
        {
            *operator_private = true;
        }
        fold(
            &server,
            &mut turn,
            vec![
                complete(StopReason::ToolUse),
                tool_result("A", "a", vec![]),
                private.clone(),
            ],
        )
        .await;
        assert!(server.fold_operator_chunk(&private, &mut turn).await);
        let conversation = server.conversation.lock().await;
        let row = &conversation.messages[0];
        let names: Vec<_> = row.tool_calls.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["echo", team_proposal::TEAM_PROPOSAL_TOOL_NAME]);
        assert_eq!(spans(row)[0].tool_calls, 2);
        assert_eq!(results(row)[1].as_deref(), Some("proposal shown"));
        assert!(
            !row.content.contains("proposal"),
            "private calls never fold into prose"
        );
        let public = crate::infrastructure::runtime::event_bus::public_transcript_message(row);
        assert_eq!(public.tool_calls.len(), 1);
        assert!(
            !serde_json::to_string(&public)
                .unwrap()
                .contains("proposal shown")
        );
        drop(conversation);
        fold(
            &server,
            &mut turn,
            vec![text("visible"), complete(StopReason::EndTurn)],
        )
        .await;
        assert_eq!(
            reply_rx.await.unwrap(),
            "\n[tool use: echo (id: A)]\nvisible"
        );
    }

    fn thinking(content: &str) -> StreamChunk {
        StreamChunk::Thinking {
            content: content.into(),
            parent_tool_use_id: None,
        }
    }

    /// The nine-part fixture of one tool loop: `A I1 R1 B X I2 R2 C Y`, as the
    /// provider streamed it.
    fn tool_loop() -> Vec<StreamChunk> {
        vec![
            thinking("A-reasoning"),
            tool_use("1", "read"),
            complete(StopReason::ToolUse),
            tool_result("1", "result-one", vec![]),
            thinking("B-reasoning"),
            text("X-answer"),
            tool_use("2", "grep"),
            complete(StopReason::ToolUse),
            tool_result("2", "result-two", vec![]),
            thinking("C-reasoning"),
            text("Y-answer"),
            complete(StopReason::EndTurn),
        ]
    }

    /// Story 22.0c AC1: each provider response keeps the order its reasoning,
    /// text and tool calls arrived in, not one aggregate thinking block; the
    /// aggregates are unchanged and the order survives a save and reload.
    #[tokio::test]
    async fn story22_0c_a_response_keeps_the_order_its_runs_arrived_in() {
        use crate::domain::models::SpanSegment::{Call, Reasoning, Text};
        let tmp = tempfile::tempdir().unwrap();
        let (server, storage) = server(tmp.path());
        let mut turn = AssistantTurnBuffer::default();
        fold(
            &server,
            &mut turn,
            vec![
                thinking("R1"),
                text("a"),
                thinking("R2"),
                text("b"),
                tool_use("A", "echo"),
                text("c"),
                complete(StopReason::ToolUse),
                tool_result("A", "ok", vec![]),
                thinking("R3"),
                text("done"),
                complete(StopReason::EndTurn),
            ],
        )
        .await;
        let conversation = server.conversation.lock().await;
        let rows = &conversation.messages;
        assert_eq!(rows.len(), 2, "one row per provider response");
        let first = spans(&rows[0])[0];
        assert_eq!(
            first.order,
            [
                Reasoning { bytes: 2 },
                Text { bytes: 1 },
                Reasoning { bytes: 2 },
                Text { bytes: 1 },
                Call,
                Text { bytes: 1 },
            ]
        );
        assert_eq!(
            first.reasoning.as_deref(),
            Some("R1R2"),
            "aggregate unchanged"
        );
        assert_eq!(rows[0].content, "abc");
        assert_eq!(
            spans(&rows[1])[0].order,
            [Reasoning { bytes: 2 }, Text { bytes: 4 }]
        );
        let reloaded = storage.load_conversation("buffer").await.unwrap().unwrap();
        assert_eq!(
            spans(&reloaded.messages[0])[0].order,
            first.order,
            "the order is part of the saved row"
        );
    }

    /// Story 22.0c AC2: the row an observer receives carries the order as lengths
    /// of text it already holds, drops the span, and a withheld proposal call
    /// leaves no step behind; nothing private or new in text reaches the wire.
    #[tokio::test]
    async fn story22_0c_the_observer_row_carries_the_order_and_no_private_text() {
        use crate::domain::models::SpanSegment::{Call, Reasoning, Text};
        let tmp = tempfile::tempdir().unwrap();
        let (server, _storage) = server(tmp.path());
        let mut turn = AssistantTurnBuffer::default();
        fold(
            &server,
            &mut turn,
            vec![
                thinking("think"),
                tool_use("A", "echo"),
                tool_use("P", team_proposal::TEAM_PROPOSAL_TOOL_NAME),
                text("tail"),
                replay("REPLAY-CANARY"),
                complete(StopReason::EndTurn),
            ],
        )
        .await;
        let conversation = server.conversation.lock().await;
        let row = &conversation.messages[0];
        let public = crate::infrastructure::runtime::event_bus::public_transcript_message(row);
        let order = crate::domain::models::turn::projected_timeline(&public)
            .expect("the observer row keeps its order");
        assert_eq!(
            order,
            [Reasoning { bytes: 5 }, Call, Text { bytes: 4 }],
            "the proposal call's step is gone with the call"
        );
        assert!(
            !public
                .content_blocks
                .iter()
                .any(|b| matches!(b, ContentBlockType::ResponseSpan(_))),
            "the span itself stays operator-side"
        );
        let wire = serde_json::to_string(&public).unwrap();
        assert!(!wire.contains("REPLAY-CANARY"), "{wire}");
        // The only new bytes are the lengths: removing the block removes them all.
        let mut without = public.clone();
        without
            .content_blocks
            .retain(|b| !matches!(b, ContentBlockType::Timeline(_)));
        let delta = wire.len() - serde_json::to_string(&without).unwrap().len();
        assert!(delta < 128, "{delta} bytes of order for a 3-step row");
        assert_eq!(public.content, "tail");
    }

    /// Story 22.0c AC3/AC6 keystone: the same stream, folded by the daemon, saved,
    /// projected to an attach snapshot and decoded as a reconnecting client
    /// would, paints the same Stage as a client that watched it live and
    /// committed it — and the thinking is folded off the flat answer text.
    #[tokio::test]
    async fn story22_0c_a_reconnect_paints_what_the_live_client_committed() {
        use crate::adapters::daemon::protocol::{AttachMode, AttachSnapshot, DaemonFrame};
        use crate::adapters::tui::state::TuiState;
        use crate::infrastructure::runtime::attach_loop::{apply_client_event, seed_conversation};
        use crate::infrastructure::runtime::event_bus::{RawEvent, RawEventKind};

        // Live: the events the daemon forwarded, applied through the client's
        // own reducer and commit.
        let clock = crate::domain::clock::MockClock::new(std::time::Instant::now());
        let mut live = Conversation::default();
        let mut streaming = crate::domain::models::StreamingState::default();
        let (mut reducer, _) = crate::domain::services::reducer::test_reducer_state(0);
        let mut state = TuiState::new(100, 40);
        let mut mode = crate::domain::models::PermissionMode::Normal;
        for chunk in tool_loop() {
            apply_client_event(
                RawEvent {
                    conversation_id: Some("buffer".into()),
                    timestamp_ms: 0,
                    kind: RawEventKind::Provider(chunk),
                },
                &mut live,
                &mut streaming,
                &mut reducer,
                &mut state,
                &mut mode,
                &clock,
            );
        }
        assert_eq!(live.turns.len(), 1, "the loop commits one typed turn");

        // Reconnect: the daemon persists per response; the attach snapshot is the
        // public projection, through the wire codec.
        let tmp = tempfile::tempdir().unwrap();
        let (server, _storage) = server(tmp.path());
        let mut turn = AssistantTurnBuffer::default();
        fold(&server, &mut turn, tool_loop()).await;
        let transcript: Vec<ChatMessage> = server
            .conversation
            .lock()
            .await
            .messages
            .iter()
            .map(crate::infrastructure::runtime::event_bus::public_transcript_message)
            .collect();
        assert_eq!(transcript.len(), 3, "one daemon row per provider response");
        let frame = DaemonFrame::AttachAck {
            granted_mode: AttachMode::ReadOnly,
            snapshot: AttachSnapshot {
                conversation_id: "buffer".into(),
                transcript,
                permission_mode: crate::domain::models::PermissionMode::Normal,
                channels: vec![],
                blocked_actions_waiting: 0,
                pending_consent_cards: 0,
                retained_approvals: 0,
                peer_row_controls: Default::default(),
                peer_row_revision: 0,
                recipient_context_ids: vec![],
                withheld_tool_inputs: vec![],
                effort: None,
            },
        };
        let wire = serde_json::to_vec(&frame).unwrap();
        let DaemonFrame::AttachAck { snapshot, .. } = serde_json::from_slice(&wire).unwrap() else {
            unreachable!()
        };
        let reconnected = seed_conversation(&snapshot);
        assert_eq!(
            reconnected.turns.len(),
            1,
            "the tool loop folds into one typed turn"
        );

        // The typed parts agree, in order, with every body and pairing.
        let shape = |turn: &crate::domain::models::Turn| {
            use crate::domain::models::turn::TurnPart;
            let mut parts = Vec::new();
            let mut results = Vec::new();
            for part in &turn.parts {
                match part {
                    TurnPart::Reasoning { text, .. } => parts.push(format!("think:{text}")),
                    TurnPart::Prose { text, .. } => parts.push(format!("prose:{text}")),
                    TurnPart::ToolInvocation { tool, id, .. } => {
                        parts.push(format!("call:{tool}"));
                        results.push((id.0, None::<String>));
                    }
                    TurnPart::ToolResult { refs, output, .. } => {
                        let slot = results.iter_mut().find(|(id, _)| *id == refs.0).unwrap();
                        slot.1 = Some(output.content.clone());
                    }
                    TurnPart::ProviderReplay { .. } => panic!("replay never reaches a client"),
                }
            }
            (
                parts,
                results.into_iter().map(|(_, r)| r).collect::<Vec<_>>(),
            )
        };
        let expected = (
            vec![
                "think:A-reasoning",
                "call:read",
                "think:B-reasoning",
                "prose:X-answer",
                "call:grep",
                "think:C-reasoning",
                "prose:Y-answer",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
            vec![Some("result-one".to_owned()), Some("result-two".to_owned())],
        );
        assert_eq!(shape(&live.turns[0]), expected, "live");
        assert_eq!(shape(&reconnected.turns[0]), expected, "reconnect");
        // The flat row text is the answer only, on both.
        for conversation in [&live, &reconnected] {
            let row = conversation.messages.last().unwrap();
            assert_eq!(row.content, "X-answerY-answer");
        }

        // And the Stage paints the same thing.
        let paint = |conversation: &Conversation| -> String {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).unwrap();
            let theme = crate::adapters::tui::theme::Theme::dark();
            // The attached host folds thinking by default, as the local one (D7).
            let mut tab = crate::adapters::tui::state::TabRenderState {
                reasoning: crate::domain::models::ReasoningDisplay::Folded,
                ..Default::default()
            };
            let tab_state =
                crate::domain::models::tab::TabState::from_conversation(0, conversation.clone());
            terminal
                .draw(|f| {
                    crate::adapters::tui::widgets::chat_pane::render_attached(
                        f,
                        f.area(),
                        &tab_state.conversation,
                        &tab_state.streaming,
                        &tab_state.view_state,
                        &theme,
                        &mut tab,
                        &Default::default(),
                        &Default::default(),
                    );
                })
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content
                .chunks(100)
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .map(|row| row.trim_end().to_owned())
                .collect::<Vec<_>>()
                .join("\n")
        };
        // The client's own session-start row precedes a reconnect, and the wall time of
        // a thinking run is a fact only a watcher recorded (the daemon keeps order, not
        // clocks); everything else the Stage paints is equal.
        let mut reconnected_rows = reconnected.clone();
        assert!(reconnected_rows.messages.remove(0).synthetic);
        let watched = paint(&live).replace(" · <0.1s", "");
        let reloaded = paint(&reconnected_rows);
        assert_eq!(watched, reloaded, "live and reconnect Stage differ");
        assert!(
            watched.contains("X-answer") && watched.contains("Y-answer"),
            "{watched}"
        );
        // Folded by default (D7): the bodies are not on the Stage, the rows are.
        assert!(watched.contains("Thinking"), "{watched}");
        assert!(!watched.contains("A-reasoning"), "{watched}");
    }

    /// Story 22.0c AC5 (D10): the daemon's channel answer never carries thinking,
    /// however the response interleaves it.
    #[tokio::test]
    async fn story22_0c_the_channel_reply_never_carries_thinking() {
        let tmp = tempfile::tempdir().unwrap();
        let (server, _storage) = server(tmp.path());
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        *server.pending_channel_response_tx.lock().await = Some(PendingChannelReply {
            tx: reply_tx,
            fold: TurnReplyFold::default(),
        });
        let mut turn = AssistantTurnBuffer::default();
        fold(
            &server,
            &mut turn,
            vec![
                thinking("SECRET-PLAN"),
                text("hello"),
                thinking("MORE-SECRET"),
                complete(StopReason::EndTurn),
            ],
        )
        .await;
        let reply = reply_rx.await.unwrap();
        assert_eq!(reply, "hello");
    }
}
