//! The feed's rules, driven through its public operations with a clock the test steers.

use super::*;
use crate::adapters::share::projection::{PeerDelta, decode_delta, decode_snapshot, rows_of};
use crate::domain::models::{
    ChatMessage, ContentBlockType, MessageRole, StopReason, StreamChunk, ToolCallInfo,
    ToolResultInfo,
};
use crate::infrastructure::runtime::event_bus::RawEventKind;

const INPUT: &str = "SENTINEL-TOOL-INPUT-7f3a";
const RESULT: &str = "SENTINEL-TOOL-RESULT-2b9c";
const THINKING: &str = "SENTINEL-THINKING-e19d";
const CALL_ID: &str = "SENTINEL-PROVIDER-CALL-id-55";
const PUBLIC: &str = "PUBLIC-PROSE-positive-control";
const BOOT: [u8; 16] = [3; 16];

fn tick(seconds: u64) -> Tick {
    Tick::at(BOOT, seconds * 1_000_000_000)
}

fn event(chunk: StreamChunk) -> RawEvent {
    RawEvent {
        conversation_id: Some("conv".into()),
        timestamp_ms: 1,
        kind: RawEventKind::Provider(chunk),
    }
}

fn text(content: &str) -> RawEvent {
    event(StreamChunk::Text {
        content: content.into(),
        parent_tool_use_id: None,
    })
}

fn history() -> Vec<ChatMessage> {
    vec![
        ChatMessage {
            id: "u1".into(),
            role: MessageRole::User,
            content: "please look".into(),
            content_blocks: vec![ContentBlockType::Text],
            ..Default::default()
        },
        ChatMessage {
            id: "a1".into(),
            role: MessageRole::Assistant,
            content: PUBLIC.into(),
            content_blocks: vec![
                ContentBlockType::Text,
                ContentBlockType::Thinking(THINKING.into()),
            ],
            tool_calls: vec![ToolCallInfo {
                id: CALL_ID.into(),
                name: "bash".into(),
                input: serde_json::json!({ "command": INPUT }),
                result: Some(ToolResultInfo {
                    content: RESULT.into(),
                    is_error: true,
                    images: Vec::new(),
                    diff: Default::default(),
                }),
                started_at_ms: Some(1),
                completed_at_ms: Some(2),
                status: None,
                provider_id: Some(CALL_ID.into()),
            }],
            ..Default::default()
        },
    ]
}

fn live_events() -> Vec<RawEvent> {
    vec![
        text(PUBLIC),
        event(StreamChunk::Thinking {
            content: THINKING.into(),
            parent_tool_use_id: None,
        }),
        event(StreamChunk::ToolUse {
            id: CALL_ID.into(),
            name: "bash".into(),
            input: serde_json::json!({ "command": INPUT }),
        }),
        event(StreamChunk::ToolResult {
            id: CALL_ID.into(),
            content: RESULT.into(),
            is_error: false,
            operator_private: false,
            writer_only: false,
            diff: Default::default(),
            images: Vec::new(),
        }),
        event(StreamChunk::Error {
            content: format!("failed with {INPUT}"),
        }),
        event(StreamChunk::Text {
            content: format!("inside a subagent {INPUT}"),
            parent_tool_use_id: Some(CALL_ID.into()),
        }),
        event(StreamChunk::TurnComplete {
            stop_reason: StopReason::EndTurn,
            explicit_terminal: true,
        }),
    ]
}

fn holder(feed: &mut Feed, now: Tick) -> HolderFeed {
    let snapshot = feed.snapshot(rows_of(&history()), false);
    HolderFeed::new(LinkId::random(), snapshot, now)
}

fn cursor(snapshot: u64, seq: u64) -> Cursor {
    Cursor { snapshot, seq }
}

fn sent(pull: Pull) -> ShareOp {
    match pull {
        Pull::Send(op) => op,
        other => panic!("expected a frame, got {other:?}"),
    }
}

#[test]
fn initial_history_and_live_paths_carry_no_tool_input_or_result_text() {
    let mut feed = Feed::new();
    let mut guest = holder(&mut feed, tick(0));
    for event in live_events() {
        feed.publish(&event);
    }
    // Everything the holder would be sent, on both paths, as the bytes it would read.
    let id = guest.snapshot_id();
    let mut snapshot_bytes = Vec::new();
    let mut deltas = Vec::new();
    let mut seq = 0;
    while let Pull::Send(op) = guest.pull(&feed, cursor(id, seq), tick(1)) {
        match op {
            ShareOp::Chunk(body) => snapshot_bytes.extend_from_slice(body.data.as_bytes()),
            ShareOp::Delta(body) => deltas.push(decode_delta(body.data.as_bytes()).unwrap()),
            other => panic!("{other:?}"),
        }
        seq += 1;
    }
    assert!(seq > 1, "control: the load and the live entries were sent");
    let rendered = format!(
        "{:?} {:?}",
        decode_snapshot(&snapshot_bytes).unwrap(),
        deltas
    );
    for sentinel in [INPUT, RESULT, THINKING, CALL_ID] {
        assert!(!rendered.contains(sentinel), "{sentinel} reached a guest");
        assert!(!String::from_utf8_lossy(&snapshot_bytes).contains(sentinel));
    }
    assert!(rendered.contains(PUBLIC), "control: public prose is shown");
    assert!(
        rendered.contains("bash"),
        "control: the tool's name is shown"
    );
    assert!(
        deltas.contains(&PeerDelta::TurnEnd) && deltas.len() == 4,
        "text, tool start, tool done, turn end only: {deltas:?}"
    );
}

#[test]
fn a_tool_call_is_named_by_a_digest_that_pairs_its_start_and_end() {
    let mut feed = Feed::new();
    for event in live_events() {
        feed.publish(&event);
    }
    // A snapshot taken after the events has them behind its watermark: nothing is owed.
    let snapshot = feed.snapshot(Vec::new(), false);
    let mut guest = HolderFeed::new(LinkId::random(), snapshot.clone(), tick(0));
    sent(guest.pull(&feed, cursor(snapshot.id(), 0), tick(0)));
    assert_eq!(
        guest.pull(&feed, cursor(snapshot.id(), 1), tick(0)),
        Pull::Wait
    );
    // A holder of an earlier snapshot is owed them.
    let mut early = Feed::new();
    let snapshot = early.snapshot(Vec::new(), false);
    for event in live_events() {
        early.publish(&event);
    }
    let mut guest = HolderFeed::new(LinkId::random(), snapshot.clone(), tick(0));
    let mut seen = Vec::new();
    for seq in 0..=5 {
        if let Pull::Send(ShareOp::Delta(body)) =
            guest.pull(&early, cursor(snapshot.id(), seq), tick(0))
        {
            if let Ok(PeerDelta::ToolStart { call, .. } | PeerDelta::ToolDone { call, .. }) =
                decode_delta(body.data.as_bytes())
            {
                seen.push(call);
            }
        }
    }
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0], seen[1], "one digest names start and end");
    assert_ne!(seen[0], CALL_ID);
}

fn many_rows(count: usize) -> Vec<PeerRow> {
    (0..count)
        .map(|n| PeerRow {
            id: format!("m{n}"),
            speaker: "agent".into(),
            text: "x".repeat(900),
            tool: None,
        })
        .collect()
}

#[test]
fn a_long_history_is_cut_into_chunks_of_at_most_32_kib_and_bounded_at_a_megabyte() {
    let mut feed = Feed::new();
    let snapshot = feed.snapshot(many_rows(3000), false);
    assert!(snapshot.chunk_count() > 1);
    let mut guest = HolderFeed::new(LinkId::random(), snapshot.clone(), tick(0));
    let mut bytes = Vec::new();
    for index in 0..snapshot.chunk_count() {
        match sent(guest.pull(&feed, cursor(snapshot.id(), index), tick(0))) {
            ShareOp::Chunk(body) => {
                assert!(body.data.as_bytes().len() <= MAX_CHUNK_BYTES);
                assert_eq!(body.last, index + 1 == snapshot.chunk_count());
                assert_eq!(u64::from(body.index), index);
                bytes.extend_from_slice(body.data.as_bytes());
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(bytes.len() <= 1024 * 1024);
    let data = decode_snapshot(&bytes).unwrap();
    assert!(
        data.omitted_before,
        "the oldest rows were left out and it says so"
    );
    assert_eq!(
        data.rows.last().unwrap().id,
        "m2999",
        "the newest rows stay"
    );
}

#[test]
fn credit_is_the_cursor_one_item_and_never_more_than_was_sent() {
    let mut feed = Feed::new();
    let snapshot = feed.snapshot(many_rows(200), false);
    assert!(snapshot.chunk_count() >= 3);
    let mut guest = HolderFeed::new(LinkId::random(), snapshot.clone(), tick(0));
    let id = snapshot.id();
    // Nothing sent: a cursor that claims items is not credit.
    assert_eq!(guest.pull(&feed, cursor(id, 2), tick(0)), Pull::Invalid);
    assert_eq!(guest.pull(&feed, cursor(id, 1000), tick(0)), Pull::Invalid);
    // One pull, one frame; the same cursor again is the same frame (duplicate credit).
    let first = sent(guest.pull(&feed, cursor(id, 0), tick(0)));
    assert_eq!(sent(guest.pull(&feed, cursor(id, 0), tick(0))), first);
    // Only the one beyond what was sent is open.
    assert_eq!(guest.pull(&feed, cursor(id, 2), tick(0)), Pull::Invalid);
    assert!(
        matches!(sent(guest.pull(&feed, cursor(id, 1), tick(0))), ShareOp::Chunk(body) if body.index == 1)
    );
}

#[test]
fn a_lost_last_acknowledgement_costs_one_duplicate_and_a_break_resumes_at_its_cursor() {
    let mut feed = Feed::new();
    let snapshot = feed.snapshot(many_rows(200), false);
    let load = snapshot.chunk_count();
    let mut guest = HolderFeed::new(LinkId::random(), snapshot.clone(), tick(0));
    let id = snapshot.id();
    for index in 0..load {
        sent(guest.pull(&feed, cursor(id, index), tick(index)));
    }
    // The holder got the last chunk but its acknowledgement was lost: it asks again for it.
    let again = sent(guest.resume(&feed, cursor(id, load - 1), tick(load)));
    assert!(
        matches!(&again, ShareOp::Chunk(body) if body.last && u64::from(body.index) == load - 1)
    );
    // At the boundary: caught up, so it waits, and the next entry reaches it by poll.
    assert_eq!(guest.pull(&feed, cursor(id, load), tick(load)), Pull::Wait);
    assert_eq!(guest.poll(&feed), Pull::Wait);
    feed.publish(&text("fresh"));
    let delta = sent(guest.poll(&feed));
    let ShareOp::Delta(body) = delta else {
        panic!("a delta");
    };
    assert_eq!(body.seq, snapshot.watermark() + 1);
    assert_eq!(
        decode_delta(body.data.as_bytes()).unwrap(),
        PeerDelta::Text {
            speaker: "agent".into(),
            text: "fresh".into()
        }
    );
    // Delivered once: nothing is left to poll until the holder asks again.
    assert_eq!(guest.poll(&feed), Pull::Wait);
    // A break at a cursor in the middle of the load resumes there, not at the start.
    let mut other = HolderFeed::new(LinkId::random(), snapshot.clone(), tick(0));
    sent(other.pull(&feed, cursor(id, 0), tick(0)));
    sent(other.pull(&feed, cursor(id, 1), tick(1)));
    assert!(
        matches!(sent(other.resume(&feed, cursor(id, 1), tick(2))), ShareOp::Chunk(body) if body.index == 1)
    );
}

#[test]
fn a_stale_cursor_a_stalled_load_and_a_fallen_behind_holder_start_again_from_a_new_snapshot() {
    let mut feed = Feed::new();
    let snapshot = feed.snapshot(many_rows(200), false);
    let id = snapshot.id();
    let mut guest = HolderFeed::new(LinkId::random(), snapshot.clone(), tick(0));
    sent(guest.pull(&feed, cursor(id, 0), tick(0)));

    // A cursor of another snapshot is not in this stream.
    assert_eq!(guest.pull(&feed, cursor(id + 7, 1), tick(1)), Pull::Reset);

    // A load that stalls 20 s on the suspend-inclusive clock is over; one tick short is not.
    let mut slow = HolderFeed::new(LinkId::random(), snapshot.clone(), tick(0));
    sent(slow.pull(&feed, cursor(id, 0), tick(0)));
    let just_short = Tick::at(BOOT, 20 * 1_000_000_000 - 1);
    assert!(matches!(
        slow.pull(&feed, cursor(id, 1), just_short),
        Pull::Send(_)
    ));
    let mut stalled = HolderFeed::new(LinkId::random(), snapshot.clone(), tick(0));
    sent(stalled.pull(&feed, cursor(id, 0), tick(0)));
    assert_eq!(stalled.pull(&feed, cursor(id, 1), tick(20)), Pull::Reset);

    // The new snapshot starts the stream over, and its first pull names it.
    let fresh = feed.snapshot(many_rows(2), false);
    let fresh_id = fresh.id();
    stalled.restart(fresh, tick(21));
    assert_eq!(stalled.snapshot_id(), fresh_id);
    assert!(
        matches!(sent(stalled.pull(&feed, cursor(fresh_id, 0), tick(21))), ShareOp::Chunk(body) if body.snapshot == fresh_id)
    );

    // Entries that left the ring: a holder owed one of them cannot be served the gap.
    let mut behind = Feed::new();
    let first = behind.snapshot(Vec::new(), false);
    let mut late = HolderFeed::new(LinkId::random(), first.clone(), tick(0));
    sent(late.pull(&behind, cursor(first.id(), 0), tick(0)));
    for n in 0..(MAX_LIVE_ENTRIES + 5) {
        behind.publish(&text(&format!("entry {n}")));
    }
    assert_eq!(
        late.pull(&behind, cursor(first.id(), 1), tick(1)),
        Pull::Reset
    );
}

#[test]
fn live_entries_are_bounded_in_number_and_a_long_text_is_split_in_order() {
    let mut feed = Feed::new();
    let before = feed.snapshot(Vec::new(), false);
    let long = "é".repeat(20_000);
    let made = feed.publish(&text(&long));
    assert!(made > 1, "split into several entries");
    let mut guest = HolderFeed::new(LinkId::random(), before.clone(), tick(0));
    let mut rebuilt = String::new();
    sent(guest.pull(&feed, cursor(before.id(), 0), tick(0)));
    for seq in 1..=made as u64 {
        let ShareOp::Delta(body) = sent(guest.pull(&feed, cursor(before.id(), seq), tick(0)))
        else {
            panic!("a delta");
        };
        assert!(body.data.as_bytes().len() <= MAX_CHUNK_BYTES);
        if let PeerDelta::Text { text, .. } = decode_delta(body.data.as_bytes()).unwrap() {
            rebuilt.push_str(&text);
        }
    }
    assert_eq!(rebuilt, long);
    for n in 0..(MAX_LIVE_ENTRIES * 2) {
        feed.publish(&text(&format!("{n}")));
    }
    assert!(feed.entries.len() <= MAX_LIVE_ENTRIES);
}

#[test]
fn an_event_that_is_not_the_responses_words_or_a_tool_status_makes_no_entry() {
    let mut feed = Feed::new();
    for kind in [
        RawEventKind::SystemNotice {
            level: crate::domain::models::NoticeLevel::Info,
            message: INPUT.into(),
        },
        RawEventKind::PeerSystemNotice {
            level: crate::domain::models::NoticeLevel::Info,
            message: INPUT.into(),
        },
        RawEventKind::ModeChanged(crate::domain::models::PermissionMode::Normal),
    ] {
        let made = feed.publish(&RawEvent {
            conversation_id: None,
            timestamp_ms: 0,
            kind,
        });
        assert_eq!(made, 0);
    }
    assert_eq!(feed.publish(&text("")), 0, "empty words are nothing");
}

const OTHER_PARTY: &str = "SENTINEL-OTHER-PARTY-TEXT-81c2";

/// Another party's text (a paired peer, a local session, a room, a background result) is a row
/// of the user's role carrying the peer-text mark. It is shown to a holder as `peer`, as one
/// fixed sentence, on the first load and on every reload, and never live.
#[test]
fn another_partys_text_is_a_peer_row_of_one_fixed_sentence_and_never_crosses_live() {
    use crate::domain::models::HistorySource;
    let marked = ChatMessage {
        id: "p1".into(),
        role: MessageRole::User,
        content: format!("[peer message from agent-x] {OTHER_PARTY}"),
        content_blocks: vec![ContentBlockType::PeerText],
        ..Default::default()
    };
    let by_source = ChatMessage {
        id: "p2".into(),
        role: MessageRole::User,
        content: OTHER_PARTY.into(),
        history_source: HistorySource::PeerDisplay,
        ..Default::default()
    };
    let assistant = ChatMessage {
        id: "p3".into(),
        role: MessageRole::Assistant,
        content: OTHER_PARTY.into(),
        content_blocks: vec![ContentBlockType::PeerText],
        ..Default::default()
    };
    let rows = rows_of(&[marked, by_source, assistant]);
    assert_eq!(rows.len(), 3);
    for row in &rows {
        assert_eq!(row.speaker, "peer", "{row:?}");
        assert_eq!(
            row.text,
            crate::adapters::share::projection::PEER_TEXT_WITHHELD
        );
        assert!(!format!("{row:?}").contains(OTHER_PARTY));
    }
    // Live: another party's words make no entry at all.
    let peer_event = RawEvent {
        conversation_id: Some("conv".into()),
        timestamp_ms: 1,
        kind: RawEventKind::PeerProvider(StreamChunk::Text {
            content: OTHER_PARTY.into(),
            parent_tool_use_id: None,
        }),
    };
    assert!(crate::adapters::share::projection::project_peer_delta(&peer_event).is_none());
    // The control: an unmarked user row is still the operator's, in full.
    let plain = ChatMessage {
        id: "u9".into(),
        role: MessageRole::User,
        content: PUBLIC.into(),
        ..Default::default()
    };
    let rows = rows_of(&[plain]);
    assert_eq!(
        (rows[0].speaker.as_str(), rows[0].text.as_str()),
        ("user", PUBLIC)
    );
}
