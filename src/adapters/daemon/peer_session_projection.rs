//! Story 26.4 split (`nx/s264a`) — inert peer session disclosure projection.
//!
//! A pure, local, read-only mapping of an in-memory session snapshot plus the
//! pending decision list into the view a peer may be shown. It offers no link,
//! accepts no peer and transmits nothing: nothing here is serialized to a wire,
//! no frame, listener, grant, command or configuration switch exists, and no
//! production caller binds it (DF-26-4-PEER-PROJECTION, trigger 26.4 task 1c).
//!
//! **This is not an authorization boundary.** It neither mints nor validates
//! authority and infers no permission from a peer identity or status; a later
//! binder must check recipient, scope, session generation and revocation first.
//!
//! The mapping is an allow-list. `ChatMessage` and `ToolCallInfo` are rebuilt
//! field by field with no `..Default::default()`, so a field added later does
//! not reach a peer until this file names it. Retained: public transcript prose,
//! tool names, tool results (images emptied) and provenance. Never retained:
//! tool inputs, operator-private content blocks (thinking, provider replay,
//! response spans, notices), writer-only snapshot fields, and every pending
//! decision's payload or handle. Decisions survive only as counts.

use super::protocol::{AttachSnapshot, MAX_FRAME_BYTES, ToolInputWithheld, WithheldToolInput};
use crate::domain::models::{
    ChatMessage, ContentBlockType, SendAuthorization, ToolCallInfo, ToolResultInfo,
};

/// Envelope reserve kept free of the same 8 MiB attach bound the writer path
/// obeys ([`MAX_FRAME_BYTES`]).
const ENVELOPE_RESERVE: usize = 64 * 1024;

/// Largest serialized size of the retained transcript plus withheld-input
/// entries.
pub(super) const PEER_VIEW_BUDGET_BYTES: usize = MAX_FRAME_BYTES as usize - ENVELOPE_RESERVE;

/// How a pending decision is classified by its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingDecisionKind {
    Ordinary,
    Elevated,
    Consent,
}

/// One pending decision as the server holds it. Only its kind is ever read by
/// the projection; the handle and payload exist to be refused.
#[derive(Debug, Clone)]
pub(super) struct PendingDecision {
    pub(super) kind: PendingDecisionKind,
    pub(super) handle: String,
    pub(super) payload: String,
}

/// Count-only decision information. There is deliberately no handle, id,
/// choice or payload field: a count never becomes a review handle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct DecisionCounts {
    pub(super) ordinary: usize,
    pub(super) elevated: usize,
    pub(super) consent: usize,
}

/// The peer-visible view of a session. Not `Serialize`: it is never put on a wire here.
#[derive(Debug, Clone)]
pub(super) struct PeerSessionView {
    pub(super) conversation_id: String,
    pub(super) transcript: Vec<ChatMessage>,
    pub(super) withheld_tool_inputs: Vec<WithheldToolInput>,
    pub(super) decisions: DecisionCounts,
    /// Serialized size of the full transcript when the bound dropped the oldest
    /// messages; `None` when nothing was dropped.
    pub(super) truncated_from_bytes: Option<u64>,
}

#[derive(Default)]
struct ByteCount(usize);

impl std::io::Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_bytes(value: &impl serde::Serialize) -> usize {
    let mut count = ByteCount::default();
    serde_json::to_writer(&mut count, value).expect("projection serializes domain values");
    count.0
}

fn peer_visible_block(block: &ContentBlockType) -> bool {
    matches!(
        block,
        ContentBlockType::Text
            | ContentBlockType::PeerText
            | ContentBlockType::ToolCall
            | ContentBlockType::ToolResult
            | ContentBlockType::Error
            | ContentBlockType::Feedback
    )
}

fn project_call(call: &ToolCallInfo) -> ToolCallInfo {
    ToolCallInfo {
        id: call.id.clone(),
        name: call.name.clone(),
        input: serde_json::Value::Null,
        result: call.result.as_ref().map(|result| ToolResultInfo {
            content: result.content.clone(),
            is_error: result.is_error,
            images: Vec::new(),
            // Write diffs carry file contents; they are not peer-visible.
            diff: Default::default(),
        }),
        started_at_ms: call.started_at_ms,
        completed_at_ms: call.completed_at_ms,
        status: call.status.clone(),
        provider_id: call.provider_id.clone(),
    }
}

fn project_message(message: &ChatMessage) -> ChatMessage {
    ChatMessage {
        id: message.id.clone(),
        role: message.role,
        content: message.content.clone(),
        content_blocks: message
            .content_blocks
            .iter()
            .filter(|block| peer_visible_block(block))
            .cloned()
            .collect(),
        tool_calls: message.tool_calls.iter().map(project_call).collect(),
        created_at: message.created_at,
        token_count: message.token_count,
        history_source: message.history_source,
        stop_reason: message.stop_reason.clone(),
        synthetic: message.synthetic,
        images: Vec::new(),
        origin: message.origin,
        authorship: message.authorship,
        send_authorization: SendAuthorization::Unknown,
        retracted_at_ms: message.retracted_at_ms,
    }
}

/// Serialized size of a view's retained transcript and withheld entries — the
/// quantity [`PEER_VIEW_BUDGET_BYTES`] bounds.
pub(super) fn retained_bytes(view: &PeerSessionView) -> usize {
    serialized_bytes(&view.transcript) + serialized_bytes(&view.withheld_tool_inputs)
}

/// Map `snapshot` and `pending` to the peer-visible view. Pure and local.
///
/// Oldest messages are dropped, whole, until the retained size fits
/// [`PEER_VIEW_BUDGET_BYTES`], matching the writer path's attach bounding.
pub(super) fn project_peer_session(
    snapshot: &AttachSnapshot,
    pending: &[PendingDecision],
) -> PeerSessionView {
    let mut transcript: Vec<ChatMessage> =
        snapshot.transcript.iter().map(project_message).collect();
    let mut withheld: Vec<WithheldToolInput> = Vec::new();
    // Per-message cost with its withheld entries and one comma each.
    let mut costs = Vec::with_capacity(transcript.len());
    for message in &transcript {
        let mut cost = serialized_bytes(message) + 1;
        for call in &message.tool_calls {
            let entry = WithheldToolInput {
                message_id: message.id.clone(),
                tool_call_id: call.id.clone(),
                withheld: ToolInputWithheld::PeerTier,
            };
            cost += serialized_bytes(&entry) + 1;
            withheld.push(entry);
        }
        costs.push(cost);
    }
    // `[]` for each of the two arrays; commas counted per element overcount by
    // at most one each, so the estimate is conservative.
    let mut estimate = 4 + costs.iter().sum::<usize>();
    let mut truncated_from_bytes = None;
    let mut remove = 0;
    if estimate > PEER_VIEW_BUDGET_BYTES {
        truncated_from_bytes = Some(estimate as u64);
        while estimate > PEER_VIEW_BUDGET_BYTES && remove < costs.len() {
            estimate -= costs[remove];
            remove += 1;
        }
    }
    transcript.drain(..remove);
    withheld.retain(|entry| {
        transcript
            .iter()
            .any(|message| message.id == entry.message_id)
    });

    let mut decisions = DecisionCounts::default();
    for decision in pending {
        match decision.kind {
            PendingDecisionKind::Ordinary => decisions.ordinary += 1,
            PendingDecisionKind::Elevated => decisions.elevated += 1,
            PendingDecisionKind::Consent => decisions.consent += 1,
        }
    }

    PeerSessionView {
        conversation_id: snapshot.conversation_id.clone(),
        transcript,
        withheld_tool_inputs: withheld,
        decisions,
        truncated_from_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{MessageRole, PermissionMode};

    const TOOL_INPUT: &str = "SENTINEL-TOOL-INPUT-7f3a";
    const ORDINARY_PAYLOAD: &str = "SENTINEL-ORDINARY-PAYLOAD-91bc";
    const ORDINARY_HANDLE: &str = "SENTINEL-ORDINARY-HANDLE-22de";
    const ELEVATED_PAYLOAD: &str = "SENTINEL-ELEVATED-PAYLOAD-5c40";
    const ELEVATED_HANDLE: &str = "SENTINEL-ELEVATED-HANDLE-a8f1";
    const CONSENT_PAYLOAD: &str = "SENTINEL-CONSENT-PAYLOAD-0d6e";
    const CONSENT_HANDLE: &str = "SENTINEL-CONSENT-HANDLE-b3c7";
    const PUBLIC_TEXT: &str = "PUBLIC-TRANSCRIPT-TEXT-positive-control";
    const PRIVATE_THINKING: &str = "SENTINEL-THINKING-e19d";

    fn message(id: &str, content: &str) -> ChatMessage {
        ChatMessage {
            id: id.to_owned(),
            role: MessageRole::Assistant,
            content: content.to_owned(),
            content_blocks: vec![ContentBlockType::Text],
            ..Default::default()
        }
    }

    fn tool_message(id: &str) -> ChatMessage {
        let mut m = message(id, PUBLIC_TEXT);
        m.content_blocks
            .push(ContentBlockType::Thinking(PRIVATE_THINKING.to_owned()));
        m.send_authorization = SendAuthorization::Unknown;
        m.tool_calls.push(ToolCallInfo {
            id: format!("{id}-call"),
            name: "bash".to_owned(),
            input: serde_json::json!({ "command": TOOL_INPUT }),
            result: Some(ToolResultInfo {
                content: "public tool result".to_owned(),
                is_error: false,
                images: Vec::new(),
                diff: Default::default(),
            }),
            started_at_ms: Some(1),
            completed_at_ms: Some(2),
            status: None,
            provider_id: None,
        });
        m
    }

    fn snapshot(transcript: Vec<ChatMessage>) -> AttachSnapshot {
        AttachSnapshot {
            conversation_id: "conv-1".to_owned(),
            transcript,
            permission_mode: PermissionMode::Normal,
            channels: Vec::new(),
            blocked_actions_waiting: 0,
            pending_consent_cards: 0,
            retained_approvals: 0,
            peer_row_controls: Default::default(),
            peer_row_revision: 0,
            recipient_context_ids: vec!["SENTINEL-RECIPIENT-CTX".to_owned()],
            withheld_tool_inputs: Vec::new(),
            effort: None,
        }
    }

    fn pending() -> Vec<PendingDecision> {
        vec![
            PendingDecision {
                kind: PendingDecisionKind::Ordinary,
                handle: ORDINARY_HANDLE.to_owned(),
                payload: ORDINARY_PAYLOAD.to_owned(),
            },
            PendingDecision {
                kind: PendingDecisionKind::Elevated,
                handle: ELEVATED_HANDLE.to_owned(),
                payload: ELEVATED_PAYLOAD.to_owned(),
            },
            PendingDecision {
                kind: PendingDecisionKind::Consent,
                handle: CONSENT_HANDLE.to_owned(),
                payload: CONSENT_PAYLOAD.to_owned(),
            },
            PendingDecision {
                kind: PendingDecisionKind::Ordinary,
                handle: "other-handle".to_owned(),
                payload: "other-payload".to_owned(),
            },
        ]
    }

    #[test]
    fn forbidden_sentinels_are_absent_and_public_text_is_retained() {
        let snap = snapshot(vec![tool_message("m1")]);
        let view = project_peer_session(&snap, &pending());
        let rendered = format!("{view:?}");
        for sentinel in [
            TOOL_INPUT,
            ORDINARY_PAYLOAD,
            ORDINARY_HANDLE,
            ELEVATED_PAYLOAD,
            ELEVATED_HANDLE,
            CONSENT_PAYLOAD,
            CONSENT_HANDLE,
            PRIVATE_THINKING,
            "SENTINEL-RECIPIENT-CTX",
        ] {
            assert!(
                !rendered.contains(sentinel),
                "{sentinel} leaked into the view"
            );
        }
        // Positive control: the check above can fail.
        assert!(rendered.contains(PUBLIC_TEXT));
        assert!(rendered.contains("public tool result"));
        assert!(format!("{snap:?}").contains(TOOL_INPUT));
        assert_eq!(view.transcript.len(), 1);
        assert!(view.transcript[0].tool_calls[0].input.is_null());
        assert_eq!(view.conversation_id, "conv-1");
    }

    #[test]
    fn tool_inputs_are_withheld_with_a_typed_reason_per_call() {
        let snap = snapshot(vec![tool_message("m1"), tool_message("m2")]);
        let view = project_peer_session(&snap, &[]);
        assert_eq!(
            view.withheld_tool_inputs,
            vec![
                WithheldToolInput {
                    message_id: "m1".to_owned(),
                    tool_call_id: "m1-call".to_owned(),
                    withheld: ToolInputWithheld::PeerTier,
                },
                WithheldToolInput {
                    message_id: "m2".to_owned(),
                    tool_call_id: "m2-call".to_owned(),
                    withheld: ToolInputWithheld::PeerTier,
                },
            ]
        );
        // The source is untouched: projection copies, it never mutates the writer's data.
        assert_eq!(
            snap.transcript[0].tool_calls[0].input["command"],
            TOOL_INPUT
        );
    }

    #[test]
    fn decisions_are_counts_by_kind_and_survive_no_handle_or_payload() {
        let snap = snapshot(vec![message("m1", PUBLIC_TEXT)]);
        let view = project_peer_session(&snap, &pending());
        assert_eq!(
            view.decisions,
            DecisionCounts {
                ordinary: 2,
                elevated: 1,
                consent: 1
            }
        );
        let none = project_peer_session(&snap, &[]);
        assert_eq!(none.decisions, DecisionCounts::default());
    }

    #[test]
    fn view_path_does_not_reuse_a_writer_payload() {
        // A writer-style payload carries the exact tool input and the decision
        // detail. If the view reused it, these sentinels would reach the output.
        let snap = snapshot(vec![tool_message("m1")]);
        let writer_payload = format!("{:?}", snap.transcript);
        assert!(writer_payload.contains(TOOL_INPUT));
        let view = project_peer_session(&snap, &pending());
        assert!(!format!("{:?}", view.transcript).contains(TOOL_INPUT));
        assert_ne!(format!("{:?}", view.transcript), writer_payload);
        assert!(view.transcript[0].tool_calls[0].input.is_null());
    }

    #[test]
    fn operator_private_blocks_and_authorization_marks_are_dropped() {
        let mut m = tool_message("m1");
        m.send_authorization = SendAuthorization::Unknown;
        let view = project_peer_session(&snapshot(vec![m]), &[]);
        let blocks = &view.transcript[0].content_blocks;
        assert!(blocks.contains(&ContentBlockType::Text));
        assert!(
            !blocks
                .iter()
                .any(|b| matches!(b, ContentBlockType::Thinking(_)))
        );
    }

    #[test]
    fn output_stays_within_the_attach_bound_and_drops_only_the_oldest() {
        let half = PEER_VIEW_BUDGET_BYTES / 2;
        // Fits: two near-half messages plus a small one.
        let fits = snapshot(vec![
            message("a", &"x".repeat(half - 2_000)),
            message("b", &"y".repeat(half - 2_000)),
            message("c", "tail"),
        ]);
        let view = project_peer_session(&fits, &[]);
        assert_eq!(view.transcript.len(), 3);
        assert_eq!(view.truncated_from_bytes, None);
        assert!(retained_bytes(&view) <= PEER_VIEW_BUDGET_BYTES);

        // Over: the oldest goes, the newest messages stay intact.
        let over = snapshot(vec![
            message("a", &"x".repeat(half + 4_000)),
            message("b", &"y".repeat(half - 2_000)),
            message("c", "tail"),
        ]);
        let view = project_peer_session(&over, &[]);
        let ids: Vec<_> = view.transcript.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["b", "c"]);
        assert!(view.truncated_from_bytes.is_some());
        assert!(retained_bytes(&view) <= PEER_VIEW_BUDGET_BYTES);
    }

    #[test]
    fn a_single_message_larger_than_the_bound_yields_an_empty_transcript() {
        let huge = snapshot(vec![message("a", &"x".repeat(PEER_VIEW_BUDGET_BYTES + 1))]);
        let view = project_peer_session(&huge, &[]);
        assert!(view.transcript.is_empty());
        assert!(view.truncated_from_bytes.is_some());
    }

    #[test]
    fn withheld_entries_follow_the_messages_that_remain() {
        let half = PEER_VIEW_BUDGET_BYTES / 2;
        let mut old = tool_message("old");
        old.content = "x".repeat(half + 1_000);
        let mut mid = tool_message("mid");
        mid.content = "y".repeat(half);
        let snap = snapshot(vec![old, mid, tool_message("new")]);
        let view = project_peer_session(&snap, &[]);
        assert!(view.transcript.iter().all(|m| m.id != "old"));
        assert!(
            view.withheld_tool_inputs
                .iter()
                .all(|e| e.message_id != "old")
        );
        assert!(!view.withheld_tool_inputs.is_empty());
    }
}
