//! AC2: a local fork keeps the typed turns of the inclusive durable prefix.

use super::*;
use rustain::adapters::tui::handlers::transcript_target::{
    handle_fork_confirm, handle_rewind_fork_instead,
};
use rustain::domain::models::CheckpointId;

const SECOND_REQUEST: &str = "SECOND-REQUEST-TEXT";
const SECOND_THOUGHT: &str = "D-THOUGHT-DELTA";
const SECOND_PROSE: &str = "Z-PROSE-ZULU";

/// The AC1 assistant turn, then a distinct later one; a display-only row sits
/// between the first request and the first assistant, so live and durable
/// indexes differ by one at the cut.
async fn source() -> (Tab, FileSystemStorage, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let storage = store(dir.path());
    let mut tab = Tab::new("fork-source");
    tab.submit(REQUEST);
    tab.run_script().await;
    tab.conversation.messages.insert(
        1,
        ChatMessage {
            id: "display-only".into(),
            role: MessageRole::Assistant,
            content: "TEMPORARY-DISPLAY-ROW".into(),
            content_blocks: vec![ContentBlockType::EphemeralDisplay],
            ..Default::default()
        },
    );
    tab.submit(SECOND_REQUEST);
    let sender = tab.register();
    tab.step(&sender, thinking(SECOND_THOUGHT)).await;
    tab.step(&sender, prose(SECOND_PROSE)).await;
    Tab::send(&sender, "fork-source", done(StopReason::EndTurn));
    drop(sender);
    tab.pump().await.unwrap();
    assert_eq!(tab.conversation.turns.len(), 2);
    (tab, storage, dir)
}

fn live_index(tab: &Tab, id: &str) -> usize {
    tab.conversation
        .messages
        .iter()
        .position(|m| m.id == id)
        .unwrap()
}

async fn forked(storage: &FileSystemStorage, id: &str) -> Conversation {
    storage.load_conversation(id).await.unwrap().unwrap()
}

#[tokio::test]
async fn both_confirmations_copy_the_prefix_turns_intact_and_never_the_later_turn() {
    for via_rewind in [false, true] {
        let (tab, storage, _dir) = source().await;
        let first = tab.conversation.turns[0].clone();
        let first_row = first.id.0.clone();
        let at = live_index(&tab, &first_row);
        assert_eq!(at, 2, "the display-only row precedes the assistant");
        assert_eq!(tab.conversation.durable_message_index(at), Some(1));

        // A display-only row is not a fork target.
        let display = live_index(&tab, "display-only");
        let refused = if via_rewind {
            handle_rewind_fork_instead(&storage, &mut None, false, &tab.conversation, display).await
        } else {
            handle_fork_confirm(&storage, &mut None, false, &tab.conversation, display).await
        };
        assert!(refused.is_err(), "no clamp to another row");

        // At the assistant: its turn is copied intact, the later turn is not.
        let id = if via_rewind {
            handle_rewind_fork_instead(&storage, &mut None, false, &tab.conversation, at).await
        } else {
            handle_fork_confirm(&storage, &mut None, false, &tab.conversation, at).await
        }
        .unwrap();
        let fork = forked(&storage, &id).await;
        assert_ne!(fork.id, "fork-source");
        assert_eq!(
            fork.messages
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["user-0", first_row.as_str()]
        );
        assert_eq!(
            serde_json::to_value(&fork.turns).unwrap(),
            serde_json::to_value([&first]).unwrap(),
            "part ids, refs, facts, marks, replay and stop reason survive"
        );
        let lineage = fork.fork_source.as_ref().unwrap();
        assert_eq!(lineage.conversation_id, "fork-source");
        assert_eq!(lineage.message_index, 1);
        assert_eq!(lineage.checkpoint_id, CheckpointId(1));
        assert_eq!(fork.title, "Fork of (Untitled)");

        // The reopened fork tells the same story, and the later turn is absent.
        let mut reopened = Tab::new(&id);
        reopened.conversation = fork;
        reopened.conversation.rebuild_messages_mirror();
        assert_eq!(reopened.conversation.turns.len(), 1);
        let frame = paint(&reopened, ReasoningDisplay::Folded, 100, 60);
        assert_stage_order(&frame, true);
        for later in [
            SECOND_REQUEST,
            SECOND_THOUGHT,
            SECOND_PROSE,
            "TEMPORARY-DISPLAY-ROW",
        ] {
            assert!(!frame.text().contains(later), "{later}");
        }
        for canary in CANARIES {
            assert!(!frame.text().contains(canary));
        }

        // A cut immediately before that assistant excludes its turn.
        let before = live_index(&tab, "user-0");
        let id = if via_rewind {
            handle_rewind_fork_instead(&storage, &mut None, false, &tab.conversation, before).await
        } else {
            handle_fork_confirm(&storage, &mut None, false, &tab.conversation, before).await
        }
        .unwrap();
        let fork = forked(&storage, &id).await;
        assert_eq!(
            fork.messages
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["user-0"]
        );
        assert!(fork.turns.is_empty(), "the later turns are never copied");

        // The source is unchanged by the copy.
        let source = forked(&storage, "fork-source").await;
        assert_eq!(source.turns.len(), 2);
        assert_eq!(
            serde_json::to_value(&source.turns).unwrap(),
            serde_json::to_value(&tab.conversation.turns).unwrap()
        );
    }
}

#[tokio::test]
async fn a_live_producer_refuses_the_fork_and_nothing_is_copied() {
    let (tab, storage, _dir) = source().await;
    let at = live_index(&tab, &tab.conversation.turns[0].id.0.clone());
    let refused = handle_fork_confirm(&storage, &mut None, true, &tab.conversation, at).await;
    assert!(refused.is_err());
}
