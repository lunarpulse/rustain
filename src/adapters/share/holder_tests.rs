//! The holder's rules, driven through its public operations with a clock the test steers. Each
//! test names the rule whose removal turns it red.

use super::*;
use crate::adapters::daemon::protocol::{ReaderEvent, ReaderState};
use crate::adapters::share::grant::Role;
use crate::adapters::share::projection::{encode_delta, encode_snapshot};
use crate::adapters::share::wire::{ChunkData, MAX_CHUNK_BYTES};

const BOOT: [u8; 16] = [4; 16];

fn at(millis: u64) -> Tick {
    Tick::at(BOOT, millis * 1_000_000)
}

fn peer(n: u8) -> PeerId {
    PeerId::from_public_key(&[n; 32]).unwrap()
}

fn link() -> ShareLink {
    ShareLink::new(
        peer(2),
        LinkId::from_bytes([1; 16]),
        LinkSecret::from_bytes([2; 32]),
    )
}

fn facts(generation: u64) -> GrantFacts {
    GrantFacts {
        role: Role::View,
        dialogs: false,
        generation,
    }
}

/// A holder that has sent its claim at `0` and been granted.
fn granted() -> Holder {
    let mut holder = Holder::open(&link(), at(0)).unwrap();
    assert!(holder.claim(at(0)).is_some());
    let step = holder.granted(facts(0));
    assert!(matches!(step.send, Some(ShareOp::Pull(_))));
    holder
}

fn row(id: &str, text: &str) -> PeerRow {
    PeerRow {
        id: id.to_owned(),
        speaker: "agent".to_owned(),
        text: text.to_owned(),
        tool: None,
    }
}

/// The chunks of a snapshot of `rows`, `size` bytes at most each.
fn chunks(snapshot: u64, rows: Vec<PeerRow>, size: usize) -> Vec<ChunkBody> {
    let bytes = encode_snapshot(rows, false);
    let pieces: Vec<&[u8]> = bytes.chunks(size).collect();
    let count = pieces.len();
    pieces
        .into_iter()
        .enumerate()
        .map(|(index, piece)| ChunkBody {
            link: link().link(),
            snapshot,
            index: u32::try_from(index).unwrap(),
            last: index + 1 == count,
            data: ChunkData::new(piece.to_vec()).unwrap(),
        })
        .collect()
}

fn delta(snapshot: u64, seq: u64, delta: &PeerDelta) -> DeltaBody {
    DeltaBody {
        link: link().link(),
        snapshot,
        seq,
        data: ChunkData::new(encode_delta(delta).remove(0)).unwrap(),
    }
}

fn text(speaker: &str, words: &str) -> PeerDelta {
    PeerDelta::Text {
        speaker: speaker.to_owned(),
        text: words.to_owned(),
    }
}

fn pulled(step: &Step) -> Option<Cursor> {
    match &step.send {
        Some(ShareOp::Pull(body)) => Some(body.cursor),
        _ => None,
    }
}

fn cursor(snapshot: u64, seq: u64) -> Cursor {
    Cursor { snapshot, seq }
}

fn rows_of_step(step: &Step) -> Vec<(bool, String, String)> {
    step.events
        .iter()
        .filter_map(|event| match event {
            ReaderEvent::Rows { reset, rows, .. } => Some(
                rows.iter()
                    .map(|row| (*reset, row.id.clone(), row.text.clone()))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect()
}

fn state_of(step: &Step) -> Option<ReaderState> {
    step.events.iter().rev().find_map(|event| match event {
        ReaderEvent::State(state) => Some(state.clone()),
        _ => None,
    })
}

/// A holder with a two-chunk snapshot (id 1) loaded and live.
fn live() -> Holder {
    let mut holder = granted();
    let load = chunks(
        1,
        vec![row("m1", "history one"), row("m2", "history two")],
        40,
    );
    assert!(load.len() >= 2, "the snapshot is cut into chunks");
    for chunk in &load {
        holder.apply_chunk(chunk).unwrap();
    }
    assert_eq!(holder.state(at(0)), ReaderState::Live);
    holder
}

#[test]
fn the_claim_carries_the_secret_once_and_a_lost_answer_is_recovered_by_proof() {
    let mut holder = Holder::open(&link(), at(0)).unwrap();
    let claim = holder.claim(at(0)).expect("a claim");
    let ShareOp::Claim(body) = claim else {
        panic!("not a claim");
    };
    assert!(
        holder.claim(at(0)).is_none(),
        "the secret is not sent twice"
    );

    // The answer never came. The same holder asks again by its proof, never by the secret.
    let step = holder.broken(Sent::Claim, at(100));
    assert_eq!(
        step,
        Step::default(),
        "inside the first load nothing is shown yet"
    );
    assert!(holder.tick(at(1_050)).send.is_none(), "not yet due");
    let step = holder.tick(at(1_100));
    let Some(ShareOp::Resume(resume)) = step.send else {
        panic!("a resume was owed: {step:?}");
    };
    assert!(resume.proof == body.proof, "the same proof");
    assert_eq!(resume.generation, 1);
    assert_eq!(resume.cursor, cursor(0, 0));
}

#[test]
fn a_first_load_is_taken_in_order_with_one_credit_per_item_and_no_repeat_counts() {
    let mut holder = granted();
    let load = chunks(
        1,
        (0..6)
            .map(|n| row(&format!("m{n}"), "words words words"))
            .collect(),
        60,
    );
    assert!(load.len() >= 3, "{}", load.len());

    let first = holder.apply_chunk(&load[0]).unwrap();
    assert_eq!(
        pulled(&first),
        Some(cursor(1, 1)),
        "one pull for the item taken"
    );
    assert!(matches!(
        state_of(&first),
        Some(ReaderState::Loading { received }) if received > 0
    ));
    // A repeat of an item it holds creates no credit and shows nothing.
    assert_eq!(holder.apply_chunk(&load[0]).unwrap(), Step::default());
    // An item from beyond the next is dropped, and the credit already given is not given
    // again, however many come.
    assert_eq!(holder.apply_chunk(&load[2]).unwrap(), Step::default());
    assert_eq!(holder.apply_chunk(&load[2]).unwrap(), Step::default());
    // A part of a load it never started is asked for from the start, once.
    let strange = ChunkBody {
        snapshot: 7,
        index: 3,
        ..load[0].clone()
    };
    let again = holder.apply_chunk(&strange).unwrap();
    assert_eq!(pulled(&again), Some(cursor(0, 0)));
    assert_eq!(holder.apply_chunk(&strange).unwrap(), Step::default());

    let mut last = Step::default();
    for chunk in &load[1..] {
        last = holder.apply_chunk(chunk).unwrap();
    }
    assert_eq!(holder.state(at(0)), ReaderState::Live);
    let shown = rows_of_step(&last);
    assert_eq!(shown.len(), 6, "{shown:?}");
    assert!(
        shown.iter().all(|(reset, ..)| *reset),
        "the first load replaces"
    );
    assert_eq!(
        pulled(&last),
        Some(cursor(1, u64::try_from(load.len()).unwrap())),
        "the live stream is asked for from the end of the load"
    );
}

#[test]
fn live_entries_are_taken_once_in_order_and_grow_the_open_row() {
    let mut holder = live();
    let items = |holder: &Holder| holder.cursor();
    let base = items(&holder).seq;

    let first = holder
        .apply_delta(&delta(1, 5, &text("agent", "He")))
        .unwrap();
    assert_eq!(
        rows_of_step(&first),
        vec![(false, "live-1-5".into(), "He".into())]
    );
    assert_eq!(pulled(&first), Some(cursor(1, base + 1)));
    // Repeats and gaps change nothing and give no credit.
    assert_eq!(
        holder
            .apply_delta(&delta(1, 5, &text("agent", "He")))
            .unwrap(),
        Step::default()
    );
    assert_eq!(
        holder
            .apply_delta(&delta(1, 7, &text("agent", "x")))
            .unwrap(),
        Step::default(),
        "an entry from beyond the next is dropped"
    );

    let second = holder
        .apply_delta(&delta(1, 6, &text("agent", "llo")))
        .unwrap();
    assert_eq!(
        rows_of_step(&second),
        vec![(false, "live-1-5".into(), "Hello".into())],
        "the same row, grown"
    );

    let start = PeerDelta::ToolStart {
        call: "c1".into(),
        name: "bash".into(),
    };
    let tool = holder.apply_delta(&delta(1, 7, &start)).unwrap();
    let ReaderEvent::Rows { rows, .. } = &tool.events[0] else {
        panic!("a row");
    };
    assert_eq!(
        rows[0].tool,
        Some(ReaderTool {
            name: "bash".into(),
            is_error: false
        })
    );
    let done = PeerDelta::ToolDone {
        call: "c1".into(),
        is_error: true,
    };
    let finished = holder.apply_delta(&delta(1, 8, &done)).unwrap();
    let ReaderEvent::Rows { rows, .. } = &finished.events[0] else {
        panic!("a row");
    };
    assert_eq!(rows[0].id, "tool-c1");
    assert_eq!(
        rows[0].tool,
        Some(ReaderTool {
            name: "bash".into(),
            is_error: true
        })
    );

    // A tool ends the open row: the next words open a new one.
    let after = holder
        .apply_delta(&delta(1, 9, &text("agent", "ok")))
        .unwrap();
    assert_eq!(
        rows_of_step(&after),
        vec![(false, "live-1-9".into(), "ok".into())]
    );
    let end = holder
        .apply_delta(&delta(1, 10, &PeerDelta::TurnEnd))
        .unwrap();
    assert!(end.events.is_empty() && end.send.is_some());
    let next = holder
        .apply_delta(&delta(1, 11, &text("agent", "again")))
        .unwrap();
    assert_eq!(
        rows_of_step(&next),
        vec![(false, "live-1-11".into(), "again".into())]
    );
}

#[test]
fn an_open_row_stops_growing_at_its_bound_without_splitting_a_character() {
    let mut holder = live();
    let word = "é".repeat(4_000); // 8 KB of two-byte characters
    for seq in 5..25 {
        holder
            .apply_delta(&delta(1, seq, &text("agent", &word)))
            .unwrap();
    }
    let step = holder
        .apply_delta(&delta(1, 25, &text("agent", &word)))
        .unwrap();
    let shown = rows_of_step(&step);
    assert!(shown[0].2.len() <= MAX_OPEN_ROW_BYTES);
    assert!(shown[0].2.chars().all(|c| c == 'é'));
}

#[test]
fn the_first_load_fails_at_twenty_seconds_whatever_trickles_in() {
    let mut holder = granted();
    let load = chunks(
        1,
        (0..8)
            .map(|n| row(&format!("m{n}"), "words words words"))
            .collect(),
        60,
    );
    holder.apply_chunk(&load[0]).unwrap();
    // A chunk every few seconds, never enough to finish: the deadline does not move.
    holder.apply_chunk(&load[1]).unwrap();
    assert_eq!(holder.tick(at(19_999)), Step::default());
    let step = holder.tick(at(20_000));
    let Some(ReaderState::Failed { cause }) = state_of(&step) else {
        panic!("the load failed: {step:?}");
    };
    assert!(cause.starts_with("Could not open the session."), "{cause}");
    assert_eq!(
        holder.apply_chunk(&load[2]).unwrap_err(),
        ShareRefusal::NotPermitted,
        "nothing is taken after it failed"
    );

    // Retry starts again from a new snapshot, with a deadline of its own.
    let Some(ShareOp::Resume(resume)) = holder.retry(at(21_000)) else {
        panic!("a retry resumes");
    };
    assert_eq!(resume.cursor, cursor(0, 0));
    assert_eq!(resume.generation, 1);
    assert_eq!(holder.tick(at(40_999)).events.len(), 1, "still connecting");
    assert!(matches!(
        state_of(&holder.tick(at(41_000))),
        Some(ReaderState::Failed { .. })
    ));
}

#[test]
fn the_wait_of_a_first_load_that_has_not_been_answered_is_shown() {
    let mut holder = Holder::open(&link(), at(0)).unwrap();
    holder.claim(at(0));
    let step = holder.tick(at(3_000));
    assert_eq!(
        state_of(&step),
        Some(ReaderState::Connecting { waited_ms: 3_000 })
    );
}

#[test]
fn a_break_in_the_first_load_retries_inside_the_deadline_and_never_ends_it() {
    let mut holder = granted();
    let load = chunks(
        1,
        (0..8)
            .map(|n| row(&format!("m{n}"), "words words words"))
            .collect(),
        60,
    );
    holder.apply_chunk(&load[0]).unwrap();
    // The pull for the next item cannot be delivered.
    assert_eq!(holder.broken(Sent::Pull, at(2_000)), Step::default());
    let Some(ShareOp::Resume(resume)) = holder.tick(at(3_000)).send else {
        panic!("a resume was owed");
    };
    assert_eq!(
        resume.cursor,
        cursor(1, 1),
        "from what is held, not from the start"
    );
    // While that attempt is unanswered no second one is made.
    assert!(holder.tick(at(3_500)).send.is_none());
    let step = holder.granted(facts(1));
    assert_eq!(pulled(&step), Some(cursor(1, 1)));
    assert!(!holder.is_over());
}

/// A reader that nobody is talking to finds a break by asking again, with the cursor it
/// already holds: a repeat that is no second credit, and a failed one is a break.
#[test]
fn an_idle_live_reader_asks_again_so_that_a_silent_break_is_found() {
    let mut holder = live();
    assert!(
        holder.tick(at(1_000)).send.is_none(),
        "the first look only starts the clock"
    );
    assert!(holder.tick(at(15_999)).send.is_none());
    let step = holder.tick(at(16_000));
    let asked = pulled(&step).expect("a probe is a pull");
    assert_eq!(asked, holder.cursor(), "the cursor it holds, nothing more");
    assert!(holder.tick(at(30_999)).send.is_none(), "once per period");
    assert!(holder.tick(at(31_000)).send.is_some());
    // The probe's own failure is the break.
    let broken = holder.broken(Sent::Pull, at(31_000));
    assert_eq!(state_of(&broken), Some(ReaderState::Disconnected));
    // A reader that is not live does not probe.
    assert!(
        holder.tick(at(60_000)).send.is_some(),
        "the retry, not a probe"
    );
}

#[test]
fn a_partition_is_disconnected_not_ended() {
    let mut holder = live();
    let step = holder.broken(Sent::Pull, at(10_000));
    assert_eq!(state_of(&step), Some(ReaderState::Disconnected));
    assert!(!holder.is_over());
    // It tries again with a growing wait, and a refused attempt is a failure, not an end.
    assert!(holder.tick(at(10_999)).send.is_none());
    assert!(holder.tick(at(11_000)).send.is_some());
    holder.broken(Sent::Resume, at(11_000));
    assert!(holder.tick(at(12_999)).send.is_none(), "the wait doubled");
    assert!(holder.tick(at(13_000)).send.is_some());
    let failed = holder.refused(ShareRefusal::Expired);
    assert!(matches!(
        state_of(&failed),
        Some(ReaderState::Failed { .. })
    ));
    assert!(
        !holder.is_over(),
        "only the issuer's end or a close is final"
    );

    // The issuer's own end is.
    let end = EndBody {
        link: link().link(),
        why: EndReason::SharingOff,
    };
    let step = holder.apply_end(&end).unwrap();
    assert_eq!(
        state_of(&step),
        Some(ReaderState::Ended {
            why: EndReason::SharingOff
        })
    );
    assert!(holder.is_over());
    assert_eq!(
        holder
            .apply_delta(&delta(1, 9, &text("agent", "late")))
            .unwrap_err(),
        ShareRefusal::Expired
    );
}

#[test]
fn a_resumed_load_served_before_its_answer_is_read_takes_no_second_credit() {
    let mut holder = live();
    holder.broken(Sent::Pull, at(1_000));
    let Some(ShareOp::Resume(_)) = holder.tick(at(2_000)).send else {
        panic!("a resume");
    };
    // The issuer served the next entry as part of answering, and it arrives first.
    let served = holder
        .apply_delta(&delta(1, 5, &text("agent", "first")))
        .unwrap();
    assert!(served.send.is_some(), "its credit is the one pull");
    let answer = holder.granted(facts(1));
    assert_eq!(
        answer.send, None,
        "the answer adds no second pull for the same cursor"
    );
    assert_eq!(state_of(&answer), Some(ReaderState::Live));
}

#[test]
fn a_new_snapshot_inside_the_session_replaces_what_was_shown() {
    let mut holder = live();
    holder
        .apply_delta(&delta(1, 5, &text("agent", "old")))
        .unwrap();
    let fresh = chunks(2, vec![row("n1", "after the reset")], 4096);
    assert_eq!(fresh.len(), 1);
    let step = holder.apply_chunk(&fresh[0]).unwrap();
    assert_eq!(
        rows_of_step(&step),
        vec![(true, "n1".into(), "after the reset".into())]
    );
    assert_eq!(pulled(&step), Some(cursor(2, 1)));
    // The old stream's entries are not this one's.
    assert!(
        holder
            .apply_delta(&delta(1, 6, &text("agent", "x")))
            .is_err()
    );
}

#[test]
fn a_load_over_its_bound_or_unreadable_fails_and_is_forgotten() {
    let mut holder = granted();
    let mut failed = None;
    for index in 0..40_u32 {
        let chunk = ChunkBody {
            link: link().link(),
            snapshot: 1,
            index,
            last: false,
            data: ChunkData::new(vec![b'x'; MAX_CHUNK_BYTES]).unwrap(),
        };
        let step = holder.apply_chunk(&chunk).unwrap();
        if let Some(ReaderState::Failed { cause }) = state_of(&step) {
            failed = Some((index, cause));
            break;
        }
    }
    let (index, cause) = failed.expect("the bound was reached");
    assert_eq!(index, 32, "the 33rd chunk of 32 KiB passes 1 MiB");
    assert!(cause.contains("larger than a reader holds"), "{cause}");
    assert_eq!(holder.cursor(), cursor(0, 0), "nothing of it is kept");

    let mut holder = granted();
    let junk = ChunkBody {
        link: link().link(),
        snapshot: 1,
        index: 0,
        last: true,
        data: ChunkData::new(b"not a snapshot".to_vec()).unwrap(),
    };
    let step = holder.apply_chunk(&junk).unwrap();
    assert!(matches!(state_of(&step), Some(ReaderState::Failed { .. })));
}

#[test]
fn only_the_frames_of_this_link_are_taken_and_a_grant_names_the_role() {
    let mut holder = live();
    assert_eq!(holder.facts(), Some(facts(0)));
    let mut other = delta(1, 5, &text("agent", "x"));
    other.link = LinkId::from_bytes([9; 16]);
    assert_eq!(
        holder.apply_delta(&other).unwrap_err(),
        ShareRefusal::Expired
    );
    assert_eq!(
        holder
            .apply_counts(&CountsBody {
                link: LinkId::from_bytes([9; 16]),
                ordinary: 1,
                elevated: 0,
                consent: 0
            })
            .unwrap_err(),
        ShareRefusal::Expired
    );
    let counts = holder
        .apply_counts(&CountsBody {
            link: link().link(),
            ordinary: 1,
            elevated: 2,
            consent: 3,
        })
        .unwrap();
    assert_eq!(
        counts.events,
        vec![ReaderEvent::Counts {
            ordinary: 1,
            elevated: 2,
            consent: 3
        }]
    );
}

#[test]
fn closing_ends_the_grant_for_a_granted_reader_and_destroys_the_proof() {
    let mut ungranted = Holder::open(&link(), at(0)).unwrap();
    assert!(
        ungranted.close().is_none(),
        "nothing was granted, nothing to end"
    );
    assert!(ungranted.is_over());

    let mut holder = live();
    let Some(ShareOp::Revoke(revoke)) = holder.close() else {
        panic!("a revoke");
    };
    assert_eq!(revoke.generation, 0);
    assert!(holder.close().is_none(), "once");
    assert!(holder.resume().is_none());
    assert!(
        holder
            .apply_chunk(&chunks(1, vec![row("a", "b")], 4096)[0])
            .is_err()
    );
}

#[test]
fn a_reader_cannot_be_opened_without_a_clock() {
    assert_eq!(
        Holder::open(&link(), Tick::clockless()).unwrap_err(),
        NoClock
    );
}

#[test]
fn a_refused_answer_names_its_cause_in_words() {
    for why in [
        ShareRefusal::Off,
        ShareRefusal::Expired,
        ShareRefusal::NotAudience,
        ShareRefusal::Fenced,
        ShareRefusal::Superseded,
        ShareRefusal::NotPermitted,
        ShareRefusal::Stale,
        ShareRefusal::Overflow,
        ShareRefusal::Malformed,
        ShareRefusal::Unsupported,
    ] {
        let mut holder = Holder::open(&link(), at(0)).unwrap();
        holder.claim(at(0));
        let Some(ReaderState::Failed { cause }) = state_of(&holder.refused(why)) else {
            panic!("{why:?} failed the reader");
        };
        assert!(cause.ends_with('.') && cause.len() > 10, "{cause}");
        assert!(holder.retry(at(1)).is_some(), "{why:?}: a retry is offered");
    }
}

/// A reload inside the session (the issuer cut a new first load for a live reader) is a first
/// load with a deadline of its own: a healthy reload of a reader older than twenty seconds is
/// not failed by the age of the first one.
#[test]
fn a_reload_inside_the_session_has_a_deadline_of_its_own() {
    let mut holder = live();
    // The reader is long past its first twenty seconds.
    let _ = holder.tick(at(30_000));
    let reload = chunks(
        2,
        (0..8)
            .map(|n| row(&format!("r{n}"), "words words words"))
            .collect(),
        60,
    );
    assert!(reload.len() >= 3);
    holder.apply_chunk(&reload[0]).unwrap();
    let step = holder.tick(at(31_000));
    assert!(
        !matches!(state_of(&step), Some(ReaderState::Failed { .. })),
        "the reload is not failed by the age of the first load: {step:?}"
    );
    holder.apply_chunk(&reload[1]).unwrap();
    assert!(!matches!(
        state_of(&holder.tick(at(50_999))),
        Some(ReaderState::Failed { .. })
    ));
    // Its own deadline still holds.
    assert!(matches!(
        state_of(&holder.tick(at(51_000))),
        Some(ReaderState::Failed { .. })
    ));
}

/// A resume whose answer is lost is offered again under a newer generation, never the same one
/// (the issuer would answer `superseded` for good).
#[test]
fn a_resume_whose_answer_was_lost_is_offered_again_under_a_newer_generation() {
    let mut holder = live();
    let mut offered = Vec::new();
    holder.broken(Sent::Pull, at(1_000));
    for now in [2_000, 20_000, 60_000] {
        let Some(ShareOp::Resume(resume)) = holder.tick(at(now)).send else {
            panic!("a resume at {now}");
        };
        offered.push(resume.generation);
        // The frame arrived, the answer did not.
        holder.broken(Sent::Resume, at(now));
    }
    assert_eq!(offered, vec![1, 2, 3], "each attempt a newer generation");
    // The answer finally read names the generation the issuer holds; the next attempt is above.
    holder.granted(facts(3));
    holder.broken(Sent::Pull, at(70_000));
    let Some(ShareOp::Resume(resume)) = holder.tick(at(80_000)).send else {
        panic!("a resume");
    };
    assert_eq!(resume.generation, 4);
}

fn live_as(role: Role) -> Holder {
    let mut holder = Holder::open(&link(), at(0)).unwrap();
    holder.claim(at(0));
    holder.granted(GrantFacts {
        role,
        dialogs: false,
        generation: 0,
    });
    let load = chunks(1, vec![row("m1", "history")], 4096);
    for chunk in &load {
        holder.apply_chunk(chunk).unwrap();
    }
    assert_eq!(holder.state(at(0)), ReaderState::Live);
    holder
}

fn turn(generation: Option<u64>) -> TurnBody {
    TurnBody {
        link: link().link(),
        generation,
    }
}

#[test]
fn a_grant_is_said_before_anything_else_the_reader_shows() {
    let mut holder = Holder::open(&link(), at(0)).unwrap();
    holder.claim(at(0));
    let step = holder.granted(GrantFacts {
        role: Role::Control,
        dialogs: true,
        generation: 0,
    });
    assert_eq!(
        step.events[0],
        ReaderEvent::Granted {
            role: Role::Control,
            dialogs: true
        }
    );
    assert!(matches!(
        step.events[1],
        ReaderEvent::State(ReaderState::Loading { .. })
    ));
}

#[test]
fn a_stop_names_exactly_the_turn_the_issuer_last_said_and_only_on_a_control_link() {
    let mut view = live_as(Role::View);
    view.apply_turn(&turn(Some(3))).unwrap();
    assert_eq!(view.stop(3).unwrap_err(), StopRefused::ViewOnly);

    let mut holder = live_as(Role::Control);
    assert_eq!(
        holder.stop(3).unwrap_err(),
        StopRefused::Finished,
        "none is known"
    );
    let said = holder.apply_turn(&turn(Some(3))).unwrap();
    assert_eq!(
        said.events,
        vec![ReaderEvent::Turn {
            generation: Some(3)
        }]
    );
    assert_eq!(
        said.send, None,
        "a turn frame gives no credit and asks nothing"
    );
    assert_eq!(holder.stop(2).unwrap_err(), StopRefused::Finished);
    let Ok(ShareOp::Stop(stop)) = holder.stop(3) else {
        panic!("the observed turn is stopped");
    };
    assert_eq!((stop.turn, stop.generation), (3, 0));

    // The turn ended, or a newer one began: the confirmation of the old one stops nothing.
    holder.apply_turn(&turn(None)).unwrap();
    assert_eq!(holder.stop(3).unwrap_err(), StopRefused::Finished);
    holder.apply_turn(&turn(Some(4))).unwrap();
    assert_eq!(holder.stop(3).unwrap_err(), StopRefused::Finished);
    assert!(holder.stop(4).is_ok());

    // Not while the reader is not following the session.
    holder.broken(Sent::Pull, at(1_000));
    assert_eq!(holder.stop(4).unwrap_err(), StopRefused::Detached);
}

#[test]
fn a_turn_of_another_link_or_after_the_end_is_refused() {
    let mut holder = live_as(Role::Control);
    let other = TurnBody {
        link: LinkId::from_bytes([9; 16]),
        generation: Some(1),
    };
    assert_eq!(
        holder.apply_turn(&other).unwrap_err(),
        ShareRefusal::Expired
    );
    holder
        .apply_end(&EndBody {
            link: link().link(),
            why: EndReason::LinkRevoked,
        })
        .unwrap();
    assert_eq!(
        holder.apply_turn(&turn(Some(2))).unwrap_err(),
        ShareRefusal::Expired
    );
}

#[test]
fn a_turn_told_before_the_grant_is_shown_after_it_and_never_before() {
    let mut holder = Holder::open(&link(), at(0)).unwrap();
    holder.claim(at(0));
    let early = holder.apply_turn(&turn(Some(5))).unwrap();
    assert!(early.events.is_empty(), "nothing is shown before the grant");
    let step = holder.granted(GrantFacts {
        role: Role::Control,
        dialogs: false,
        generation: 0,
    });
    assert!(matches!(step.events[0], ReaderEvent::Granted { .. }));
    assert_eq!(
        step.events[1],
        ReaderEvent::Turn {
            generation: Some(5)
        }
    );
}

// ── Dialogs offered to this holder (Story 26.4, S4) ─────────────────────────────────────────

fn live_with_dialogs(role: Role, dialogs: bool) -> Holder {
    let mut holder = Holder::open(&link(), at(0)).unwrap();
    holder.claim(at(0));
    holder.granted(GrantFacts {
        role,
        dialogs,
        generation: 0,
    });
    for chunk in &chunks(1, vec![row("m1", "history")], 4096) {
        holder.apply_chunk(chunk).unwrap();
    }
    holder
}

fn offer(request: &str, id: &str, kind: OfferKind) -> OfferBody {
    OfferBody {
        link: link().link(),
        request: request.into(),
        offer: id.into(),
        kind,
        text: crate::adapters::share::PrivateText::new("Bash\n{}"),
        choices: match kind {
            OfferKind::Tool => Vec::new(),
            OfferKind::Question => vec![
                crate::adapters::share::OfferChoice {
                    id: "a".into(),
                    label: "Alpha".into(),
                },
                crate::adapters::share::OfferChoice {
                    id: "b".into(),
                    label: "Beta".into(),
                },
            ],
        },
    }
}

fn ref_of(request: &str, id: &str) -> GuestDecisionRef {
    GuestDecisionRef {
        request_id: request.into(),
        offer_id: id.into(),
    }
}

#[test]
fn an_offer_is_shown_only_on_a_link_that_may_decide_and_is_answered_in_its_own_shape() {
    for (role, dialogs) in [(Role::View, false), (Role::Control, false)] {
        let mut holder = live_with_dialogs(role, dialogs);
        assert_eq!(
            holder
                .apply_offer(&offer("r", "o", OfferKind::Tool))
                .unwrap_err(),
            ShareRefusal::NotPermitted,
            "{role:?} dialogs={dialogs}"
        );
        assert_eq!(
            holder
                .decide(&ref_of("r", "o"), &Decision::AllowOnce)
                .unwrap_err(),
            DecideRefused::NotGranted
        );
    }

    let mut holder = live_with_dialogs(Role::Control, true);
    let shown = holder
        .apply_offer(&offer("r", "o", OfferKind::Tool))
        .unwrap();
    assert!(matches!(
        &shown.events[..],
        [ReaderEvent::Offer(shown)] if shown.decision == ref_of("r", "o")
    ));
    holder
        .apply_offer(&offer("q", "p", OfferKind::Question))
        .unwrap();

    // A call takes allow or deny; a question one of its own ids; nothing else, nothing unknown.
    assert!(matches!(
        holder.decide(&ref_of("r", "o"), &Decision::Deny),
        Ok(ShareOp::Decide(body)) if body.request == "r" && body.offer == "o"
    ));
    assert_eq!(
        holder
            .decide(&ref_of("r", "o"), &Decision::Choose("a".into()))
            .unwrap_err(),
        DecideRefused::NotOffered
    );
    for wrong in [
        Decision::AllowOnce,
        Decision::Deny,
        Decision::Choose("c".into()),
    ] {
        assert_eq!(
            holder.decide(&ref_of("q", "p"), &wrong).unwrap_err(),
            DecideRefused::NotOffered
        );
    }
    assert!(
        holder
            .decide(&ref_of("q", "p"), &Decision::Choose("b".into()))
            .is_ok()
    );
    assert_eq!(
        holder
            .decide(&ref_of("r", "other"), &Decision::Deny)
            .unwrap_err(),
        DecideRefused::Closed
    );
    // Sending an answer does not close the offer: only the issuer's word does.
    assert!(holder.decide(&ref_of("r", "o"), &Decision::Deny).is_ok());
}

#[test]
fn a_withdrawn_offer_closes_its_card_once_and_a_foreign_link_closes_nothing() {
    let mut holder = live_with_dialogs(Role::Control, true);
    holder
        .apply_offer(&offer("r", "o", OfferKind::Tool))
        .unwrap();
    let mut foreign = WithdrawBody {
        link: LinkId::from_bytes([9; 16]),
        request: "r".into(),
        offer: "o".into(),
    };
    assert_eq!(
        holder.apply_withdraw(&foreign).unwrap_err(),
        ShareRefusal::Expired
    );
    foreign.link = link().link();
    let closed = holder.apply_withdraw(&foreign).unwrap();
    assert_eq!(
        closed.events,
        vec![ReaderEvent::OfferClosed {
            decision: ref_of("r", "o")
        }]
    );
    assert!(
        holder.apply_withdraw(&foreign).unwrap().events.is_empty(),
        "once"
    );
    assert_eq!(
        holder
            .decide(&ref_of("r", "o"), &Decision::Deny)
            .unwrap_err(),
        DecideRefused::Closed
    );
}

#[test]
fn open_offers_are_shown_again_after_a_resume_and_closed_when_the_grant_ends() {
    let mut holder = live_with_dialogs(Role::Control, true);
    holder
        .apply_offer(&offer("r", "o", OfferKind::Tool))
        .unwrap();
    holder.broken(Sent::Pull, at(1_000));
    holder.resume().expect("a resume");
    let step = holder.granted(GrantFacts {
        role: Role::Control,
        dialogs: true,
        generation: 1,
    });
    let again: Vec<_> = step
        .events
        .iter()
        .filter(|event| matches!(event, ReaderEvent::Offer(_)))
        .collect();
    assert_eq!(again.len(), 1, "the card comes back after the break");

    let ended = holder
        .apply_end(&EndBody {
            link: link().link(),
            why: EndReason::LinkRevoked,
        })
        .unwrap();
    assert!(matches!(
        &ended.events[..],
        [
            ReaderEvent::OfferClosed { decision },
            ReaderEvent::State(ReaderState::Ended { .. })
        ] if *decision == ref_of("r", "o")
    ));
}

#[test]
fn a_reader_that_is_not_following_decides_nothing() {
    let mut holder = live_with_dialogs(Role::Control, true);
    holder
        .apply_offer(&offer("r", "o", OfferKind::Tool))
        .unwrap();
    holder.broken(Sent::Pull, at(1_000));
    assert_eq!(
        holder
            .decide(&ref_of("r", "o"), &Decision::Deny)
            .unwrap_err(),
        DecideRefused::Detached
    );
}
