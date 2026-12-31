//! Story 22.0a (Option B): the local thinking timeline, fork and interruption.
//!
//! Every chunk enters through the production ingress: a registered local
//! producer, `TuiTurnLifecycle::admit`, `provider_chunk::{apply_chunk,
//! commit_turn}` (the two steps of the event loop's `ProviderChunk` branch) and
//! the real `chat_pane::render_with_search` draw. Storage is the real
//! `FileSystemStorage`. Nothing here builds a `Turn` by hand.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use ratatui::{Terminal, backend::TestBackend};
use rustain::adapters::filesystem::FileSystemStorage;
use rustain::adapters::tui::state::TabRenderState;
use rustain::adapters::tui::theme::Theme;
use rustain::adapters::tui::widgets::chat_pane::{self, ToolFocus};
use rustain::domain::clock::{Clock, MockClock};
use rustain::domain::events::AppEvent;
use rustain::domain::models::{
    ChatMessage, ContentBlockType, Conversation, MessageRole, ProviderReplayItem, ReasoningDisplay,
    StopReason, StreamChunk, StreamingState, TurnPart, UsageInfo, ViewState,
};
use rustain::domain::ports::StoragePort;
use rustain::domain::services::reducer::ReducerState;
use rustain::infrastructure::runtime::provider_chunk::{self, Applied};
use rustain::infrastructure::runtime::tui_turn_lifecycle::TuiTurnLifecycle;
use tokio_util::sync::CancellationToken;

#[path = "conformance_22_0a_local_thinking_timeline/fork.rs"]
mod fork;
#[path = "conformance_22_0a_local_thinking_timeline/interruption.rs"]
mod interruption;
#[path = "conformance_22_0a_local_thinking_timeline/prior_sessions.rs"]
mod prior_sessions;

pub const REQUEST: &str = "REQUEST-Q-TEXT";
pub const A: &str = "A-THOUGHT-ALPHA";
pub const B: &str = "B-THOUGHT-BRAVO";
pub const C: &str = "C-THOUGHT-CHARLIE";
pub const X: &str = "X-PROSE-XRAY";
pub const Y: &str = "Y-PROSE-YANKEE";
pub const R1: &str = "R1-RESULT-OUTPUT";
pub const R2: &str = "R2-RESULT-OUTPUT";
pub const CANARIES: [&str; 3] = [
    "CANARY-R1-PRIVATE",
    "CANARY-R2-PRIVATE",
    "CANARY-R3-PRIVATE",
];

pub fn thinking(text: &str) -> StreamChunk {
    StreamChunk::Thinking {
        content: text.into(),
        parent_tool_use_id: None,
    }
}

pub fn prose(text: &str) -> StreamChunk {
    StreamChunk::Text {
        content: text.into(),
        parent_tool_use_id: None,
    }
}

pub fn call(id: &str, name: &str, input: &str) -> StreamChunk {
    StreamChunk::ToolUse {
        id: id.into(),
        name: name.into(),
        input: serde_json::json!({ "q": input }),
    }
}

pub fn result(id: &str, content: &str) -> StreamChunk {
    StreamChunk::ToolResult {
        id: id.into(),
        content: content.into(),
        is_error: false,
        operator_private: false,
        writer_only: false,
        diff: Default::default(),
        images: vec![],
    }
}

pub fn replay(canary: &str) -> StreamChunk {
    StreamChunk::ProviderReplay {
        item: ProviderReplayItem {
            provider: "fixture".into(),
            model: "fixture-model".into(),
            payload: Arc::new(serde_json::json!({ "canary": canary })),
            scope: None,
        },
    }
}

pub fn usage(reasoning_tokens: u32) -> StreamChunk {
    StreamChunk::Usage {
        usage: UsageInfo {
            input_tokens: 10,
            output_tokens: reasoning_tokens + 5,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            reasoning_tokens: Some(reasoning_tokens),
            counters_observed: false,
        },
        session_id: None,
    }
}

pub fn done(reason: StopReason) -> StreamChunk {
    StreamChunk::TurnComplete {
        stop_reason: reason,
        explicit_terminal: true,
    }
}

/// The nine-event script of the story: A, I1, R1, B, X, I2, R2, C, Y, with a
/// private replay canary, a usage report and a provider terminal per response.
/// The final success terminal is held back by the producer until it ends.
pub fn script() -> Vec<StreamChunk> {
    vec![
        thinking(A),
        call("call-1", "alpha_tool", "I1-INPUT"),
        replay(CANARIES[0]),
        usage(11),
        done(StopReason::ToolUse),
        result("call-1", R1),
        thinking(B),
        prose(X),
        call("call-2", "beta_tool", "I2-INPUT"),
        replay(CANARIES[1]),
        usage(22),
        done(StopReason::ToolUse),
        result("call-2", R2),
        thinking(C),
        prose(Y),
        replay(CANARIES[2]),
        usage(33),
        done(StopReason::EndTurn),
    ]
}

/// One tab's local state plus the production lifecycle that feeds it.
pub struct Tab {
    pub id: String,
    pub clock: MockClock,
    pub reducer: ReducerState,
    pub streaming: StreamingState,
    pub conversation: Conversation,
    pub lifecycle: TuiTurnLifecycle,
    pub bus: tokio::sync::mpsc::UnboundedSender<AppEvent>,
    pub events: tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
}

impl Tab {
    pub fn new(id: &str) -> Self {
        let clock = MockClock::at_wall_ms(1_700_000_000_000);
        let (bus, events) = tokio::sync::mpsc::unbounded_channel();
        Self {
            id: id.into(),
            reducer: ReducerState::new(clock.wall_now_ms(), clock.now()),
            clock,
            streaming: StreamingState::default(),
            conversation: Conversation {
                id: id.into(),
                ..Default::default()
            },
            lifecycle: TuiTurnLifecycle::default(),
            bus,
            events,
        }
    }

    pub fn submit(&mut self, text: &str) {
        self.conversation.messages.push(ChatMessage {
            id: format!("user-{}", self.conversation.messages.len()),
            role: MessageRole::User,
            content: text.into(),
            ..Default::default()
        });
    }

    pub fn register(&mut self) -> tokio::sync::mpsc::UnboundedSender<AppEvent> {
        self.lifecycle
            .register(
                self.id.clone(),
                CancellationToken::new(),
                "fixture-model".into(),
                self.bus.clone(),
            )
            .1
    }

    pub fn send(
        sender: &tokio::sync::mpsc::UnboundedSender<AppEvent>,
        id: &str,
        chunk: StreamChunk,
    ) {
        sender
            .send(AppEvent::ProviderChunk {
                conversation_id: id.into(),
                chunk,
            })
            .unwrap();
    }

    /// Receive the next queued event, admit it, and run the event loop's
    /// `ProviderChunk` steps. `None` when admission refused it.
    pub async fn pump(&mut self) -> Option<Applied> {
        let event = self.events.recv().await.expect("an event was queued");
        let (AppEvent::ProviderChunk { chunk, .. }, _model) = self.lifecycle.admit(event)? else {
            return None;
        };
        let Applied { action, committed } = provider_chunk::apply_chunk(
            &mut self.reducer,
            &mut self.streaming,
            &mut self.conversation,
            chunk,
            &self.clock,
        );
        let committed_some = committed.is_some();
        if let Some(turn) = committed {
            provider_chunk::commit_turn(&mut self.conversation, turn);
        }
        Some(Applied {
            action,
            committed: committed_some.then(|| self.conversation.turns.last().unwrap().clone()),
        })
    }

    /// Send `chunk` from `sender` after a 1 s tick and pump it through.
    pub async fn step(
        &mut self,
        sender: &tokio::sync::mpsc::UnboundedSender<AppEvent>,
        chunk: StreamChunk,
    ) {
        self.clock.advance(std::time::Duration::from_millis(1000));
        Self::send(sender, &self.id.clone(), chunk);
        self.pump().await.expect("the live producer is admitted");
    }

    /// Run the whole script through one producer; the last chunk is its
    /// held-back success terminal, released when the producer ends.
    pub async fn run_script(&mut self) {
        let sender = self.register();
        let mut chunks = script();
        let terminal = chunks.pop().unwrap();
        for chunk in chunks {
            self.step(&sender, chunk).await;
        }
        self.clock.advance(std::time::Duration::from_millis(1000));
        Self::send(&sender, &self.id.clone(), terminal);
        drop(sender);
        self.pump().await.expect("the terminal is admitted");
    }
}

pub struct Frame {
    pub lines: Vec<String>,
    pub top: usize,
    pub items: Vec<(usize, String)>,
}

impl Frame {
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    /// Row of the first line containing `needle` at or after `from`.
    pub fn row(&self, needle: &str, from: usize) -> usize {
        self.lines[from..]
            .iter()
            .position(|l| l.contains(needle))
            .map(|i| i + from)
            .unwrap_or_else(|| panic!("`{needle}` not painted after row {from}:\n{}", self.text()))
    }
}

/// Paint the conversation through the real draw call.
pub fn paint(tab: &Tab, display: ReasoningDisplay, width: u16, height: u16) -> Frame {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    let mut render = TabRenderState::default();
    render.set_reasoning(display);
    let mut result = None;
    terminal
        .draw(|frame| {
            let area = frame.area();
            result = Some(chat_pane::render_with_search(
                frame,
                area,
                &tab.conversation,
                tab.reducer.open_turn.as_ref(),
                &tab.streaming,
                &ViewState::default(),
                &tab.clock,
                0,
                false,
                &Theme::dark(),
                &mut render,
                &BTreeMap::new(),
                None,
                None,
                &[],
                &[],
                None,
                None,
                tab.reducer.open_prose.as_deref(),
                ToolFocus {
                    current: None,
                    inspector_marker: false,
                    blocks: true,
                },
            ));
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let lines: Vec<String> = (0..buffer.area().height)
        .map(|y| {
            (0..buffer.area().width)
                .map(|x| buffer.cell((x, y)).unwrap().symbol())
                .collect::<String>()
        })
        .collect();
    let top = lines
        .iter()
        .position(|l| l.contains("You:"))
        .expect("the request row is painted");
    let _ = result.expect("drawn");
    Frame {
        lines,
        top,
        items: render.item_boundaries.clone(),
    }
}

/// The S-TOOL Output body of the Stage item `id`, resolved from the live
/// conversation exactly as the inspector opens it.
pub fn inspect_output(tab: &Tab, id: &str) -> String {
    use rustain::adapters::tui::{state::TuiState, tool_inspector};
    let mut state = TuiState::new(100, 40);
    state.focus = rustain::domain::models::FocusState::Chat;
    state.focused_item_id = Some(id.to_owned());
    assert!(
        tool_inspector::inspect_focused(&mut state, &tab.conversation, None),
        "{id} resolves to a tool invocation"
    );
    tool_inspector::refresh(&mut state, &tab.conversation, None, &tab.clock, 1);
    let inspector = state.tool_inspectors.values().next().unwrap();
    inspector
        .rows()
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every file under `dir`, as text, for on-disk canary checks.
pub fn disk(dir: &Path) -> String {
    let mut out = String::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.push_str(&disk(&path));
        } else if let Ok(text) = std::fs::read_to_string(&path) {
            out.push_str(&text);
        }
    }
    out
}

/// The painted order of the nine-event script, one needle per visible run.
pub fn assert_stage_order(frame: &Frame, folded: bool) {
    let mut at = frame.row(REQUEST, 0);
    let next = |needle: &str, at: &mut usize| {
        *at = frame.row(needle, *at + 1);
    };
    next("◇ Thinking", &mut at); // A
    next("alpha_tool", &mut at);
    next("◇ Thinking", &mut at); // B
    next(X, &mut at);
    next("beta_tool", &mut at);
    next("◇ Thinking", &mut at); // C
    next(Y, &mut at);
    if folded {
        for thought in [A, B, C] {
            assert!(!frame.text().contains(thought), "{thought} is folded");
        }
    }
}

/// The turn's parts as `kind:body` in array order.
pub fn signature(turn: &rustain::domain::models::Turn) -> Vec<String> {
    turn.parts
        .iter()
        .map(|part| match part {
            TurnPart::Reasoning { text, .. } => format!("reasoning:{text}"),
            TurnPart::Prose { text, .. } => format!("prose:{text}"),
            TurnPart::ToolInvocation { tool, args, .. } => format!("call:{tool}:{args}"),
            TurnPart::ToolResult { output, .. } => format!("result:{}", output.content),
            TurnPart::ProviderReplay { item, .. } => {
                format!("replay:{}", item.payload["canary"].as_str().unwrap_or(""))
            }
        })
        .collect()
}

pub fn interruption_conversation_file(dir: &Path) -> std::path::PathBuf {
    interruption::conversation_file(dir).unwrap_or_else(|| {
        panic!(
            "no session file in {dir:?}: {:?}",
            std::fs::read_dir(dir).map(|d| d.map(|e| e.unwrap().path()).collect::<Vec<_>>())
        )
    })
}

pub fn store(dir: &Path) -> FileSystemStorage {
    FileSystemStorage::new(dir.join("sessions"))
}

#[tokio::test]
async fn the_nine_event_script_is_one_timeline_live_committed_and_reloaded() {
    let mut tab = Tab::new("timeline");
    tab.submit(REQUEST);
    let sender = tab.register();
    let mut chunks = script();
    let terminal = chunks.pop().unwrap();
    let mut live = None;
    for (i, chunk) in chunks.into_iter().enumerate() {
        tab.step(&sender, chunk).await;
        // Paint at every boundary; keep the frame with Y still open.
        let frame = paint(&tab, ReasoningDisplay::Folded, 100, 60);
        if i == 14 {
            live = Some(frame);
        }
    }
    let live = live.unwrap();
    tab.clock.advance(std::time::Duration::from_millis(1000));
    Tab::send(&sender, "timeline", terminal);
    drop(sender);
    let applied = tab.pump().await.unwrap();
    assert!(applied.committed.is_some(), "the success terminal commits");

    // The canonical turn: visible parts in array order, replay in position.
    assert_eq!(tab.conversation.turns.len(), 1);
    let turn = tab.conversation.turns[0].clone();
    assert_eq!(
        signature(&turn),
        [
            format!("reasoning:{A}"),
            r#"call:alpha_tool:{"q":"I1-INPUT"}"#.into(),
            format!("replay:{}", CANARIES[0]),
            format!("result:{R1}"),
            format!("reasoning:{B}"),
            format!("prose:{X}"),
            r#"call:beta_tool:{"q":"I2-INPUT"}"#.into(),
            format!("replay:{}", CANARIES[1]),
            format!("result:{R2}"),
            format!("reasoning:{C}"),
            format!("prose:{Y}"),
            format!("replay:{}", CANARIES[2]),
        ]
    );
    // Response endpoints and call ids, independent of layout.
    assert_eq!(
        turn.responses
            .iter()
            .map(|m| (m.end, m.call_ids.clone()))
            .collect::<Vec<_>>(),
        [
            (3, vec!["call-1".to_string()]),
            (8, vec!["call-2".to_string()]),
            (12, vec![]),
        ]
    );
    // Results pair with their invocation by `refs`.
    let ids: Vec<_> = turn
        .parts
        .iter()
        .filter_map(|p| match p {
            TurnPart::ToolInvocation { id, .. } => Some(*id),
            _ => None,
        })
        .collect();
    let refs: Vec<_> = turn
        .parts
        .iter()
        .filter_map(|p| match p {
            TurnPart::ToolResult { refs, .. } => Some(*refs),
            _ => None,
        })
        .collect();
    assert_eq!(ids, refs);
    // Recorded facts: each run's own wall time and provider-reported tokens.
    let facts: Vec<_> = turn
        .parts
        .iter()
        .filter_map(|p| match p {
            TurnPart::Reasoning {
                duration_ms,
                tokens,
                ..
            } => Some((*duration_ms, *tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(
        facts,
        [
            (Some(1000), Some(11)),
            (Some(1000), Some(22)),
            (Some(1000), Some(33))
        ]
    );

    // Stage: request -> folded A -> tool 1 -> folded B -> X -> tool 2 -> folded C -> Y.
    let committed = paint(&tab, ReasoningDisplay::Folded, 100, 60);
    assert_stage_order(&live, true);
    assert_stage_order(&committed, true);
    assert!(committed.text().contains("◇ Thinking · 1.0s · 11 tokens"));
    assert!(committed.text().contains("◇ Thinking · 1.0s · 22 tokens"));
    assert!(committed.text().contains("◇ Thinking · 1.0s · 33 tokens"));
    // Results sit with their invocation, by `refs`: the tool rows carry the
    // completed state, and each inspector opens its own result.
    assert!(committed.text().contains("✓ alpha_tool"));
    assert!(committed.text().contains("✓ beta_tool"));
    let tools: Vec<_> = committed
        .items
        .iter()
        .filter(|(_, id)| id.starts_with("tc_"))
        .map(|(_, id)| id.clone())
        .collect();
    assert_eq!(tools.len(), 2);
    assert!(inspect_output(&tab, &tools[0]).contains(R1));
    assert!(inspect_output(&tab, &tools[1]).contains(R2));
    assert!(!inspect_output(&tab, &tools[0]).contains(R2));
    // Each thought is readable independently through the same item ids.
    let thoughts: Vec<_> = committed
        .items
        .iter()
        .filter(|(_, id)| id.starts_with("rs_"))
        .map(|(_, id)| id.clone())
        .collect();
    for (id, want) in thoughts.iter().zip([A, B, C]) {
        assert_eq!(
            rustain::adapters::tui::block_viewer::reasoning_source_of(
                &tab.conversation.turns,
                None,
                id
            )
            .as_deref(),
            Some(want)
        );
    }
    for canary in CANARIES {
        assert!(!committed.text().contains(canary), "replay never paints");
        assert!(!live.text().contains(canary));
    }
    // Height, paint and focus agree: every Stage item starts on its own row.
    let reasoning_items: Vec<_> = committed
        .items
        .iter()
        .filter(|(_, id)| id.starts_with("rs_"))
        .collect();
    assert_eq!(reasoning_items.len(), 3);
    for (start, id) in &committed.items {
        let row = &committed.lines[committed.top + start];
        if id.starts_with("rs_") {
            assert!(row.contains("◇ Thinking"), "{id} at {start}: {row}");
        } else if id.starts_with("tc_") {
            assert!(
                row.contains("alpha_tool") || row.contains("beta_tool"),
                "{id} at {start}: {row}"
            );
        }
    }
    // Explicit expansion shows each run's own text, not an aggregate.
    let expanded = paint(&tab, ReasoningDisplay::Expanded, 100, 80);
    let mut at = expanded.row(REQUEST, 0);
    for needle in [A, "alpha_tool", B, X, "beta_tool", C, Y] {
        at = expanded.row(needle, at + 1);
    }

    // Save and reopen through real storage: typed equality, replay on disk only.
    let dir = tempfile::tempdir().unwrap();
    let storage = store(dir.path());
    storage.save_conversation(&tab.conversation).await.unwrap();
    let on_disk = disk(dir.path());
    for canary in CANARIES {
        assert!(on_disk.contains(canary), "replay survives on disk");
    }
    let mut reopened = Tab::new("timeline");
    reopened.conversation = storage
        .load_conversation("timeline")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&reopened.conversation.turns).unwrap(),
        serde_json::to_value(&tab.conversation.turns).unwrap(),
        "the typed turn is identical after reload"
    );
    reopened.conversation.rebuild_messages_mirror();
    let after = paint(&reopened, ReasoningDisplay::Folded, 100, 60);
    assert_stage_order(&after, true);
    assert_eq!(after.lines, committed.lines, "same Stage after reload");
    assert_eq!(after.items, committed.items);
    for canary in CANARIES {
        assert!(!after.text().contains(canary));
    }
    let expanded_after = paint(&reopened, ReasoningDisplay::Expanded, 100, 80);
    assert_eq!(expanded_after.lines, expanded.lines);
}

#[tokio::test]
async fn a_text_run_then_a_later_thinking_run_keeps_that_order() {
    let mut tab = Tab::new("order");
    tab.submit(REQUEST);
    let sender = tab.register();
    for chunk in [
        prose("EARLY-TEXT"),
        thinking("LATER-THOUGHT"),
        prose("LAST-TEXT"),
    ] {
        tab.step(&sender, chunk).await;
    }
    Tab::send(&sender, "order", done(StopReason::EndTurn));
    drop(sender);
    tab.pump().await.unwrap();
    assert_eq!(
        signature(&tab.conversation.turns[0]),
        [
            "prose:EARLY-TEXT",
            "reasoning:LATER-THOUGHT",
            "prose:LAST-TEXT"
        ]
    );
    let frame = paint(&tab, ReasoningDisplay::Expanded, 100, 40);
    let early = frame.row("EARLY-TEXT", 0);
    let thought = frame.row("LATER-THOUGHT", early);
    frame.row("LAST-TEXT", thought);
}

#[tokio::test]
async fn a_provider_call_id_reused_in_separate_responses_keeps_its_own_pairing() {
    let mut tab = Tab::new("reuse");
    tab.submit(REQUEST);
    let sender = tab.register();
    for chunk in [
        call("same", "alpha_tool", "FIRST"),
        done(StopReason::ToolUse),
        result("same", "FIRST-RESULT"),
        call("same", "beta_tool", "SECOND"),
        done(StopReason::ToolUse),
        result("same", "SECOND-RESULT"),
        prose("END"),
    ] {
        tab.step(&sender, chunk).await;
    }
    Tab::send(&sender, "reuse", done(StopReason::EndTurn));
    drop(sender);
    tab.pump().await.unwrap();
    let turn = &tab.conversation.turns[0];
    assert_eq!(
        turn.responses
            .iter()
            .map(|m| m.call_ids.clone())
            .collect::<Vec<_>>(),
        [vec!["same".to_string()], vec!["same".to_string()], vec![]]
    );
    let pairs: Vec<_> = signature(turn)
        .into_iter()
        .filter(|s| s.starts_with("call:") || s.starts_with("result:"))
        .collect();
    assert_eq!(
        pairs,
        [
            r#"call:alpha_tool:{"q":"FIRST"}"#,
            "result:FIRST-RESULT",
            r#"call:beta_tool:{"q":"SECOND"}"#,
            "result:SECOND-RESULT",
        ]
    );
    let _ = ContentBlockType::EphemeralDisplay;
}
