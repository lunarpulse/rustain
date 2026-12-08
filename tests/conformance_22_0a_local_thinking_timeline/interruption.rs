//! AC4: cancellation keeps ordered thinking in the current tab only.

use super::*;
use rustain::domain::models::conversation::PersistedConversation;
use rustain::domain::models::{AssemblyBudget, InvocationStatus};
use rustain::domain::ports::ContextAssemblerPort;
use rustain::domain::services::message_builder::build_api_messages;
use rustain::infrastructure::context::WindowingAssembler;

#[derive(Clone, Copy, Debug)]
enum Cut {
    /// Open prose after X.
    Prose,
    /// Open thinking at C.
    Thinking,
    /// An invocation (I2) with no result yet.
    Unfinished,
}

fn prefix(cut: Cut) -> Vec<StreamChunk> {
    let mut chunks = script();
    chunks.truncate(match cut {
        Cut::Prose => 8,      // through X
        Cut::Thinking => 14,  // through C
        Cut::Unfinished => 9, // through I2
    });
    chunks
}

fn control_of(tab: &Tab) -> Tab {
    // The same completed history (the request) and no partial.
    let mut control = Tab::new(&tab.id);
    control.submit(REQUEST);
    control
}

/// Admitted producer events, then the real interruption.
async fn cut(cut: Cut) -> (Tab, tokio::sync::mpsc::UnboundedSender<AppEvent>) {
    let mut tab = Tab::new("cancelled");
    tab.submit(REQUEST);
    let sender = tab.register();
    for chunk in prefix(cut) {
        tab.step(&sender, chunk).await;
    }
    // A chunk and a success terminal the producer emitted but the loop has not
    // consumed: they are queued behind the cut.
    Tab::send(&sender, "cancelled", prose("STALE-AFTER-THE-CUT"));
    Tab::send(&sender, "cancelled", done(StopReason::EndTurn));
    tab.clock.advance(std::time::Duration::from_millis(500));
    let mut pending_model = Some("fixture-model".to_string());
    tab.lifecycle.interrupt(
        &mut tab.streaming,
        &mut tab.conversation,
        &mut tab.reducer,
        &tab.clock,
        &mut pending_model,
    );
    assert!(pending_model.is_none());
    (tab, sender)
}

fn expected(cut: Cut) -> Vec<String> {
    let mut parts = vec![
        format!("reasoning:{A}"),
        r#"call:alpha_tool:{"q":"I1-INPUT"}"#.to_string(),
        format!("result:{R1}"),
        format!("reasoning:{B}"),
        format!("prose:{X}"),
    ];
    match cut {
        Cut::Prose => {}
        Cut::Thinking => parts.extend([
            r#"call:beta_tool:{"q":"I2-INPUT"}"#.to_string(),
            format!("result:{R2}"),
            format!("reasoning:{C}"),
        ]),
        Cut::Unfinished => parts.extend([
            r#"call:beta_tool:{"q":"I2-INPUT"}"#.to_string(),
            "result:[aborted]".to_string(),
        ]),
    }
    parts
}

#[tokio::test]
async fn the_cut_keeps_the_typed_prefix_in_place_and_nothing_private() {
    for which in [Cut::Prose, Cut::Thinking, Cut::Unfinished] {
        let (mut tab, sender) = cut(which).await;
        let conv = &tab.conversation;
        // Exactly one cancelled terminal drained the open turn; no residue.
        assert_eq!(conv.turns.len(), 1, "{which:?}");
        let turn = &conv.turns[0];
        assert_eq!(turn.stop_reason, Some(StopReason::Cancelled));
        assert!(tab.reducer.open_turn.is_none() && tab.reducer.committed_turn.is_none());
        assert!(tab.reducer.pending_invocations.is_empty());
        assert!(tab.reducer.pending_usage.is_none());
        // Row and turn join on the turn id; part ids are the reducer's own.
        let rows: Vec<_> = conv
            .messages
            .iter()
            .filter(|m| m.is_ephemeral_display())
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, turn.id.0);
        assert_eq!(rows[0].stop_reason, Some(StopReason::Cancelled));
        assert!(conv.is_ephemeral_turn(turn));
        // The visible typed prefix, in place; replay and response marks gone.
        assert_eq!(signature(turn), expected(which), "{which:?}");
        assert!(turn.responses.is_empty());
        assert!(!serde_json::to_string(conv).unwrap().contains("CANARY"));
        let ids: Vec<_> = turn
            .parts
            .iter()
            .filter_map(|part| match part {
                TurnPart::ToolInvocation { id, .. } | TurnPart::Reasoning { id, .. } => Some(id.0),
                _ => None,
            })
            .collect();
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "stable part ids");
        // Unfinished invocations: Cancelled, ended at the cancellation clock,
        // exactly one display-only [aborted] result with the invocation's ref.
        if matches!(which, Cut::Unfinished) {
            let now = tab.clock.wall_now_ms();
            let (id, status, ended_at) = turn
                .parts
                .iter()
                .rev()
                .find_map(|p| match p {
                    TurnPart::ToolInvocation {
                        id,
                        status,
                        ended_at,
                        ..
                    } => Some((*id, status.clone(), *ended_at)),
                    _ => None,
                })
                .unwrap();
            assert_eq!(status, InvocationStatus::Cancelled);
            assert_eq!(ended_at, Some(now));
            let aborted: Vec<_> = turn
                .parts
                .iter()
                .filter_map(|p| match p {
                    TurnPart::ToolResult { refs, output, .. } if output.content == "[aborted]" => {
                        Some((*refs, output.is_error, output.images.len()))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(aborted, [(id, true, 0)]);
        }

        // The Stage paints the prefix in order, including `[aborted]`.
        let frame = paint(&tab, ReasoningDisplay::Expanded, 100, 80);
        let mut at = frame.row(REQUEST, 0);
        for needle in [A, "alpha_tool", B, X] {
            at = frame.row(needle, at + 1);
        }
        match which {
            Cut::Prose => {}
            Cut::Thinking => {
                at = frame.row("beta_tool", at + 1);
                at = frame.row(C, at + 1);
            }
            Cut::Unfinished => {
                at = frame.row("⊘ beta_tool", at + 1);
                // The display-only error result belongs to the invocation: the
                // inspector opens it by the same Stage item id.
                let tool = frame
                    .items
                    .iter()
                    .rev()
                    .find(|(_, id)| id.starts_with("tc_"))
                    .unwrap();
                assert!(inspect_output(&tab, &tool.1).contains("[aborted]"));
            }
        }
        frame.row("[interrupted]", at);
        assert!(!frame.text().contains("STALE-AFTER-THE-CUT"));
        assert!(!frame.text().contains("CANARY"));

        // A second interruption adds nothing.
        let rows_before = conv.messages.len();
        let mut model = None;
        tab.lifecycle.interrupt(
            &mut tab.streaming,
            &mut tab.conversation,
            &mut tab.reducer,
            &tab.clock,
            &mut model,
        );
        assert_eq!(tab.conversation.messages.len(), rows_before);
        assert_eq!(tab.conversation.turns.len(), 1);
        drop(sender);
    }
}

#[tokio::test]
async fn the_partial_is_never_durable_replayed_counted_or_a_target() {
    for which in [Cut::Prose, Cut::Thinking, Cut::Unfinished] {
        let (tab, _sender) = cut(which).await;
        let control = control_of(&tab);
        let conv = &tab.conversation;

        // Serialized messages and turns.
        let persisted = PersistedConversation::from_conversation(conv);
        let baseline = PersistedConversation::from_conversation(&control.conversation);
        assert_eq!(
            serde_json::to_value(&persisted.messages).unwrap(),
            serde_json::to_value(&baseline.messages).unwrap()
        );
        assert!(persisted.turns.is_empty());
        let json = serde_json::to_string(&persisted).unwrap();
        for canary in CANARIES
            .iter()
            .chain(&[A, B, X, "[aborted]", "STALE-AFTER-THE-CUT"])
        {
            assert!(!json.contains(canary), "{canary} is not durable");
        }
        // Real save and reload.
        let dir = tempfile::tempdir().unwrap();
        let storage = store(dir.path());
        storage.save_conversation(conv).await.unwrap();
        let on_disk = disk(dir.path());
        for canary in CANARIES.iter().chain(&[A, B, X, "[aborted]"]) {
            assert!(!on_disk.contains(canary), "{canary} never reaches disk");
        }
        let reloaded = storage
            .load_conversation("cancelled")
            .await
            .unwrap()
            .unwrap();
        assert!(reloaded.turns.is_empty());
        assert_eq!(reloaded.messages.len(), 1);
        assert!(reloaded.messages.iter().all(|m| !m.is_ephemeral_display()));
        // The next provider request, context windowing and compaction selection.
        assert_eq!(
            serde_json::to_value(build_api_messages(conv)).unwrap(),
            serde_json::to_value(build_api_messages(&control.conversation)).unwrap()
        );
        let assembler = WindowingAssembler::default();
        let with = assembler.assemble(conv, AssemblyBudget::new(10_000));
        let without = assembler.assemble(&control.conversation, AssemblyBudget::new(10_000));
        assert_eq!(
            serde_json::to_value(&with.messages).unwrap(),
            serde_json::to_value(&without.messages).unwrap()
        );
        assert_eq!(
            with.diagnostics.group_count,
            without.diagnostics.group_count
        );
        assert_eq!(
            rustain::domain::services::compaction::first_kept_message_id(conv),
            rustain::domain::services::compaction::first_kept_message_id(&control.conversation)
        );
        // Title predicates read the durable turn count.
        assert_eq!(conv.durable_turn_count(), 0);
        assert_eq!(control.conversation.durable_turn_count(), 0);
        // Durable coordinates: the partial is no target; the request keeps its index.
        assert_eq!(conv.durable_message_index(0), Some(0));
        assert_eq!(conv.durable_message_index(1), None);
        assert_eq!(conv.live_message_index(0), Some(0));
        assert_eq!(conv.live_message_index(1), None);
    }
}

#[tokio::test]
async fn late_old_traffic_is_refused_and_a_replacement_turn_commits_beside_one_partial() {
    let (mut tab, sender) = cut(Cut::Thinking).await;
    let partial = tab.conversation.turns[0].clone();
    // The producer's queued chunk and terminal: every one is refused.
    sender.closed().await;
    while let Ok(event) = tab.events.try_recv() {
        assert!(tab.lifecycle.admit(event).is_none(), "retired producer");
    }
    assert_eq!(
        serde_json::to_value(&tab.conversation.turns[0]).unwrap(),
        serde_json::to_value(&partial).unwrap(),
        "the old display is unchanged"
    );
    assert!(tab.reducer.open_turn.is_none());

    // A genuinely successful replacement turn still flows through admission.
    tab.submit("REPLACEMENT-REQUEST");
    let sender = tab.register();
    tab.step(&sender, prose("REPLACEMENT-ANSWER")).await;
    Tab::send(&sender, "cancelled", done(StopReason::EndTurn));
    drop(sender);
    tab.pump().await.unwrap();

    let conv = &tab.conversation;
    assert_eq!(conv.turns.len(), 2, "partial plus the real turn");
    assert_eq!(conv.durable_turn_count(), 1);
    assert_eq!(
        conv.messages
            .iter()
            .filter(|m| m.is_ephemeral_display())
            .count(),
        1,
        "exactly one partial display, not promoted through the mirror"
    );
    assert_eq!(
        conv.messages
            .iter()
            .filter(|m| m.id == partial.id.0)
            .count(),
        1
    );
    let real = &conv.turns[1];
    assert_eq!(signature(real), ["prose:REPLACEMENT-ANSWER"]);
    assert!(
        conv.messages
            .iter()
            .any(|m| m.id == real.id.0 && !m.is_ephemeral_display())
    );
    // Saved: the real turn only.
    let dir = tempfile::tempdir().unwrap();
    let storage = store(dir.path());
    storage.save_conversation(conv).await.unwrap();
    let reloaded = storage
        .load_conversation("cancelled")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reloaded
            .turns
            .iter()
            .map(|t| t.id.0.as_str())
            .collect::<Vec<_>>(),
        [real.id.0.as_str()]
    );
    // Both display and real turn paint.
    let frame = paint(&tab, ReasoningDisplay::Expanded, 100, 80);
    let mut at = frame.row(C, 0);
    at = frame.row("[interrupted]", at);
    frame.row("REPLACEMENT-ANSWER", at);
}

#[tokio::test]
async fn adapter_only_thinking_is_readable_under_its_unknown_order_label() {
    for display in [ReasoningDisplay::Folded, ReasoningDisplay::Expanded] {
        let mut tab = Tab::new("adapter-only");
        tab.submit(REQUEST);
        // The adapter's display buffers only: no reducer turn exists.
        tab.streaming = StreamingState {
            is_streaming: true,
            current_text_buffer: "ADAPTER-PROSE".into(),
            thinking_buffer: "ADAPTER-THOUGHT".into(),
            ..Default::default()
        };
        let mut model = None;
        tab.lifecycle.interrupt(
            &mut tab.streaming,
            &mut tab.conversation,
            &mut tab.reducer,
            &tab.clock,
            &mut model,
        );
        let row = tab
            .conversation
            .messages
            .iter()
            .find(|m| m.is_ephemeral_display())
            .unwrap();
        assert!(tab.conversation.turns.is_empty(), "no typed order exists");
        assert_eq!(
            row.content, "ADAPTER-PROSE",
            "thinking is not appended to prose"
        );
        let frame = paint(&tab, display, 100, 60);
        let label = frame.row("Thinking · historical order unavailable", 0);
        let prose_row = frame.row("ADAPTER-PROSE", 0);
        assert!(label > prose_row, "its own group after the prose");
        let readable = frame.text().contains("ADAPTER-THOUGHT");
        assert_eq!(readable, display == ReasoningDisplay::Expanded);
        if readable {
            let thought = frame.row("ADAPTER-THOUGHT", label);
            assert!(thought > label);
        }
        // Display-only: no durable parts, marks, timing or tokens.
        let persisted = PersistedConversation::from_conversation(&tab.conversation);
        assert!(persisted.turns.is_empty());
        assert!(
            !serde_json::to_string(&persisted)
                .unwrap()
                .contains("ADAPTER-THOUGHT")
        );
    }
}

#[tokio::test]
async fn durable_cancelled_rows_and_unrelated_display_rows_are_untouched() {
    let mut tab = Tab::new("controls");
    tab.submit(REQUEST);
    // An old durable cancelled record without the display marker stays durable.
    tab.conversation.messages.push(ChatMessage {
        id: "legacy-cancelled".into(),
        role: MessageRole::Assistant,
        content: "LEGACY-CANCELLED-PROSE".into(),
        stop_reason: Some(StopReason::Cancelled),
        ..Default::default()
    });
    // An unrelated display-only row (a plan card host).
    tab.conversation.messages.push(ChatMessage {
        id: "plan-host".into(),
        role: MessageRole::Assistant,
        content: "PLAN-CARD-HOST".into(),
        content_blocks: vec![
            ContentBlockType::PlanCard,
            ContentBlockType::EphemeralDisplay,
        ],
        ..Default::default()
    });
    let sender = tab.register();
    tab.step(&sender, prose("PARTIAL-PROSE")).await;
    let mut model = None;
    tab.lifecycle.interrupt(
        &mut tab.streaming,
        &mut tab.conversation,
        &mut tab.reducer,
        &tab.clock,
        &mut model,
    );
    let conv = &tab.conversation;
    assert!(conv.messages.iter().any(|m| m.id == "plan-host"));
    assert!(conv.turns.iter().all(|t| t.id.0 != "plan-host"));
    let dir = tempfile::tempdir().unwrap();
    let storage = store(dir.path());
    storage.save_conversation(conv).await.unwrap();
    let reloaded = storage
        .load_conversation("controls")
        .await
        .unwrap()
        .unwrap();
    let ids: Vec<_> = reloaded.messages.iter().map(|m| m.id.as_str()).collect();
    assert!(ids.contains(&"legacy-cancelled"));
    assert!(!ids.contains(&"plan-host"));
    assert!(!disk(dir.path()).contains("PARTIAL-PROSE"));
}

#[tokio::test]
async fn externally_supplied_marked_data_drops_its_turn_with_its_row_on_load() {
    // A real save, then the file is edited so a marked row has its typed body
    // beside it, as foreign marked data would.
    let mut tab = Tab::new("external");
    tab.submit(REQUEST);
    tab.run_script().await;
    let dir = tempfile::tempdir().unwrap();
    let storage = store(dir.path());
    storage.save_conversation(&tab.conversation).await.unwrap();
    let id = tab.conversation.turns[0].id.0.clone();
    let path = interruption_conversation_file(&dir.path().join("sessions"));
    let mut doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for message in doc["messages"].as_array_mut().unwrap() {
        if message["id"] == id.as_str() {
            message["contentBlocks"] = serde_json::json!(["ephemeralDisplay"]);
        }
    }
    std::fs::write(&path, serde_json::to_string(&doc).unwrap()).unwrap();
    let loaded = storage
        .load_conversation("external")
        .await
        .unwrap()
        .unwrap();
    assert!(
        loaded.turns.is_empty(),
        "the marked row's turn goes with it"
    );
    assert!(loaded.messages.iter().all(|m| m.id != id));
}

pub fn conversation_file(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    for entry in std::fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        if path.is_dir() {
            if let Some(found) = conversation_file(&path) {
                return Some(found);
            }
        } else if path.extension().is_some_and(|e| e == "json")
            && std::fs::read_to_string(&path).is_ok_and(|t| t.contains("\"messages\""))
        {
            return Some(path);
        }
    }
    None
}

#[tokio::test]
async fn export_never_carries_the_cancelled_display() {
    let (tab, _sender) = cut(Cut::Unfinished).await;
    let meta = rustain::domain::models::SessionMeta::from_conversation(&tab.conversation);
    let bytes = rustain::domain::services::export::render_conversation_markdown(
        &tab.conversation,
        &meta,
        0,
    );
    assert!(bytes.contains(REQUEST));
    for secret in [A, B, X, "beta_tool", "I2-INPUT", "[aborted]", R1, "CANARY"] {
        assert!(!bytes.contains(secret), "{secret} leaked into the export");
    }
}

#[tokio::test]
async fn removing_the_display_row_never_promotes_its_turn() {
    // Retry-style truncation at the last user row, and mirror rebuild after it.
    let (mut tab, _sender) = cut(Cut::Thinking).await;
    let partial_id = tab.conversation.turns[0].id.0.clone();
    tab.submit("RETRY-REQUEST");
    tab.conversation.truncate_messages(1);
    assert!(
        tab.conversation.turns.is_empty(),
        "row and turn leave together"
    );
    tab.conversation.rebuild_messages_mirror();
    assert!(tab.conversation.messages.iter().all(|m| m.id != partial_id));
    assert_eq!(tab.conversation.durable_turn_count(), 0);
    let dir = tempfile::tempdir().unwrap();
    let storage = store(dir.path());
    storage.save_conversation(&tab.conversation).await.unwrap();
    let on_disk = disk(dir.path());
    for secret in [A, B, C, "CANARY", "[aborted]"] {
        assert!(!on_disk.contains(secret));
    }
    let reloaded = storage
        .load_conversation("cancelled")
        .await
        .unwrap()
        .unwrap();
    assert!(reloaded.turns.is_empty());
    assert!(reloaded.messages.iter().all(|m| m.id != partial_id));
    // Identity reset (delete-all): the production reset clears turns with rows.
    let (mut tab, _sender) = cut(Cut::Prose).await;
    tab.conversation.messages.clear();
    tab.conversation.turns.clear();
    tab.conversation.rebuild_messages_mirror();
    assert!(tab.conversation.messages.is_empty() && tab.conversation.turns.is_empty());
}
