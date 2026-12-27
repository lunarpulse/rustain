//! Story 28.4, unit D7a: the conflict, bundle and disagreement frames, painted at 80x24 and
//! 60x16, and what their keys may ask for. The views are the local copies, built by hand.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::*;
use crate::adapters::tui::decision_queue::room_decide::{
    Sent, Step, bundle_command, conflict_command, disagreement_command,
};
use crate::adapters::tui::keymap::table_room::RoomCmd;

fn brief(label: &str, item: &str, author: &str, product: &str, time: &str) -> Brief {
    Brief {
        label: label.to_owned(),
        item_label: item.to_owned(),
        author: author.to_owned(),
        product: product.to_owned(),
        time: time.to_owned(),
        size: 4096,
        body: "not fetched".to_owned(),
        summary: String::new(),
        touches: Vec::new(),
    }
}

fn said(mut brief: Brief, size: u64, summary: &str) -> Brief {
    brief.size = size;
    brief.summary = summary.to_owned();
    brief
}

fn chrome() -> Chrome {
    Chrome {
        keys: Keys::default(),
        pending: 1,
    }
}

fn conflict() -> ConflictView {
    ConflictView {
        a: said(
            brief("C3a7c", "#4f2a", "dev (Kira)", "patch", "12:20"),
            6144,
            "Add --retries to fetch; the default stays 3.",
        ),
        b: said(
            brief("C0b4e", "#b310", "test (Mina)", "patch", "12:31"),
            3072,
            "Fixture change for the --retries cases.",
        ),
        shared: vec!["tests/fixtures/fetch.json".to_owned()],
        resolution: Some(said(
            brief("C7d01", "#4f2a", "dev (Kira)", "patch", "12:38"),
            4096,
            "Merge both fixtures; every case kept.",
        )),
        decided: None,
    }
}

fn bundle() -> BundleView {
    let line = |brief: Brief, covers: &str, resolves: &[&str]| BundleLine {
        brief,
        covers: covers.to_owned(),
        resolves: resolves.iter().map(|label| (*label).to_owned()).collect(),
        stale: false,
    };
    let item = |label: &str, domain: &str, holder: &str, contribution: &str| SendBackItem {
        label: label.to_owned(),
        domain: domain.to_owned(),
        holder: holder.to_owned(),
        contribution: contribution.to_owned(),
    };
    BundleView {
        revision: 1,
        author: "dev (Kira)".to_owned(),
        lines: vec![
            line(
                said(
                    brief("C7d01", "#4f2a", "dev (Kira)", "patch", "12:38"),
                    4096,
                    "Merge both fixtures; every case kept.",
                ),
                "#4f2a",
                &["C3a7c", "C0b4e"],
            ),
            line(
                said(
                    brief("C19ae", "#b310", "test (Mina)", "report", "12:12"),
                    18 * 1024,
                    "Test report: --retries 0, 1 and 3 pass.",
                ),
                "#b310",
                &[],
            ),
            line(
                said(
                    brief("C5e22", "#09cc", "docs (Joon)", "note", "12:54"),
                    2048,
                    "Docs draft: new --retries section in fetch.md.",
                ),
                "#09cc",
                &[],
            ),
        ],
        items: vec![
            item("#b310", "test", "test (Mina)", "C19ae"),
            item("#4f2a", "dev", "dev (Kira)", "C7d01"),
            item("#09cc", "docs", "docs (Joon)", "C5e22"),
        ],
        not_in: Vec::new(),
        undecided: Vec::new(),
        replaced_by: None,
    }
}

fn disagreement() -> DisagreementView {
    DisagreementView {
        item_label: "#4f2a".to_owned(),
        positions: vec![
            PositionLine {
                brief: said(
                    brief("C91fa", "#4f2a", "design (Pearl)", "position", "12:33"),
                    1024,
                    "Name it --retry-count: it says what the number counts.",
                ),
            },
            PositionLine {
                brief: said(
                    brief("Cd2c8", "#4f2a", "dev (Kira)", "position", "12:35"),
                    1024,
                    "Name it --retries: it matches the other flags.",
                ),
            },
        ],
        summary: Some(SummaryNote {
            time: "12:36".to_owned(),
            points_to: "dev (Kira)".to_owned(),
        }),
        decided: None,
    }
}

/// The inside of the frame: every row between the borders, without them, right-trimmed.
fn inside(buffer: &Buffer, width: u16, height: u16) -> Vec<String> {
    (1..height - 1)
        .map(|y| {
            (1..width - 1)
                .map(|x| buffer[(x, y)].symbol().to_owned())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

fn top_row(buffer: &Buffer, width: u16) -> String {
    (0..width)
        .map(|x| buffer[(x, 0)].symbol().to_owned())
        .collect()
}

fn frame(width: u16, height: u16, paint: impl FnOnce(Rect, &mut Buffer)) -> Buffer {
    let area = Rect::new(0, 0, width, height);
    let mut buffer = Buffer::empty(area);
    paint(area, &mut buffer);
    buffer
}

/// Everything a frame says at this size: its page at each scroll the keys reach.
fn all_text(page: &Page, width: u16, height: u16) -> String {
    let mut out = String::new();
    for scroll in 0..page.body.len() {
        let buffer = frame(width, height, |area, buf| paint(page, scroll, area, buf));
        out.push_str(&inside(&buffer, width, height).join("\n"));
        out.push('\n');
    }
    out
}

fn rows(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|row| (*row).to_owned()).collect()
}

#[test]
fn the_conflict_frame_at_80x24() {
    let (view, ask) = (conflict(), ConflictAsk::default());
    let buffer = frame(80, 24, |area, buf| {
        paint_conflict(&view, &ask, &chrome(), 0, area, buf);
    });
    assert!(top_row(&buffer, 80).contains("Decision: Decide conflict"));
    assert_eq!(
        inside(&buffer, 80, 24),
        rows(&[
            "Needs you > decide conflict | C3a7c and C0b4e | 1 pending",
            "Both change tests/fixtures/fetch.json. Nothing is discarded. You decide.",
            "No agent decides and nothing is voted.",
            "",
            "Resolving contribution from the integrator:",
            "│ C7d01 #4f2a dev (Kira) patch 12:38 Merge both fixtures; every case kept.",
            "  body 4 KB, not fetched",
            "",
            "Choose:",
            "> ( ) Accept C7d01 as the resolution of C3a7c and C0b4e",
            "  ( ) Keep C3a7c and C0b4e as they are",
            "",
            "Accept C7d01: C3a7c and C0b4e stay readable, marked resolved. The bundle can",
            "point to C7d01.",
            "Keep both: your decision closes the conflict. Both stay as they are.",
            "Your name goes on the decision and the whole room sees it.",
            "",
            "Actions become live 500 ms after first paint.",
            "",
            "",
            "",
            "[j/k] Move  [Space] Choose  [r] Read C7d01  [Esc] Later",
        ])
    );
}

#[test]
fn the_conflict_frame_at_60x16() {
    let (view, ask) = (conflict(), ConflictAsk::default());
    let buffer = frame(60, 16, |area, buf| {
        paint_conflict(&view, &ask, &chrome(), 0, area, buf);
    });
    assert_eq!(
        inside(&buffer, 60, 16),
        rows(&[
            "Needs you > decide conflict | C3a7c and C0b4e | 1 pending",
            "Both change tests/fixtures/fetch.json. Nothing is",
            "discarded. You decide.",
            "Resolving contribution from the integrator:",
            "│ C7d01 #4f2a dev (Kira) patch 12:38 Merge both fixtures;",
            "│ every case kept.",
            "  body 4 KB, not fetched",
            "Choose:",
            "> ( ) Accept C7d01 as the resolution of C3a7c and C0b4e",
            "  ( ) Keep C3a7c and C0b4e as they are",
            "Accept C7d01: C3a7c and C0b4e stay readable, marked",
            "resolved. The bundle can point to C7d01.",
            "Keep both: your decision closes the conflict. Both stay as",
            "[j/k] Move  [Space] Choose  [r] Read C7d01  [Esc] Later",
        ])
    );
    // What is below the fold is one scroll away, and the choice is above it.
    let page = conflict_page(&view, &ask, &chrome(), 58, true);
    assert!(all_text(&page, 60, 16).contains("Actions become live 500 ms after first paint."));
}

#[test]
fn the_bundle_frame_at_80x24() {
    let (view, ask) = (bundle(), BundleAsk::default());
    let buffer = frame(80, 24, |area, buf| {
        paint_bundle(&view, &ask, &chrome(), 0, area, buf);
    });
    assert!(top_row(&buffer, 80).contains("Decision: Bundle r1"));
    assert_eq!(
        inside(&buffer, 80, 24),
        rows(&[
            "Needs you > bundle r1 | 1 pending",
            "dev (Kira), the integrator, points to these contributions. A bundle adds",
            "nothing of its own.",
            "",
            "> C7d01 patch dev (Kira) 12:38 4 KB covers #4f2a",
            "  │ Merge both fixtures; every case kept. Resolves C3a7c and C0b4e.",
            "  C19ae report test (Mina) 12:12 18 KB covers #b310",
            "  │ Test report: --retries 0, 1 and 3 pass.",
            "  C5e22 note docs (Joon) 12:54 2 KB covers #09cc",
            "  │ Docs draft: new --retries section in fetch.md.",
            "",
            "Not in this bundle: nothing. Conflicts not decided: none.",
            "",
            "If you accept: the feature is done. The room keeps this record.",
            "If you send back: you pick the items to fix and say why. Each returns to taken",
            "with the same holder. The other items stay contributed.",
            "Your name goes on either choice and the whole room sees it.",
            "Actions become live 500 ms after first paint.",
            "",
            "",
            "",
            "[y] Accept  [s] Send back...  [r] Read  [j/k] Select  [Esc] Later",
        ])
    );
}

#[test]
fn the_bundle_frame_at_60x16() {
    let (view, ask) = (bundle(), BundleAsk::default());
    let buffer = frame(60, 16, |area, buf| {
        paint_bundle(&view, &ask, &chrome(), 0, area, buf);
    });
    assert_eq!(
        inside(&buffer, 60, 16),
        rows(&[
            "Needs you > bundle r1 | 1 pending",
            "dev (Kira), the integrator, points to these contributions.",
            "A bundle adds nothing of its own.",
            "> C7d01 patch dev (Kira) 12:38 4 KB covers #4f2a",
            "  │ Merge both fixtures; every case kept. Resolves C3a7c",
            "  │ and C0b4e.",
            "  C19ae report test (Mina) 12:12 18 KB covers #b310",
            "  │ Test report: --retries 0, 1 and 3 pass.",
            "  C5e22 note docs (Joon) 12:54 2 KB covers #09cc",
            "  │ Docs draft: new --retries section in fetch.md.",
            "Not in this bundle: nothing. Conflicts not decided: none.",
            "If you accept: the feature is done. The room keeps this",
            "[y] Accept  [s] Send back...  [r] Read  [j/k] Select",
            "[Esc] Later",
        ])
    );
}

fn picking() -> BundleAsk {
    let mut ask = BundleAsk::default();
    ask.open_send_back();
    ask.toggle();
    ask.start_writing();
    for c in "The 0 case needs its own timeout check. Please add it to the test report.".chars() {
        assert!(ask.type_char(c));
    }
    ask.stop_writing();
    ask
}

#[test]
fn the_send_back_step_at_80x24() {
    let (view, ask) = (bundle(), picking());
    let buffer = frame(80, 24, |area, buf| {
        paint_bundle(&view, &ask, &chrome(), 0, area, buf);
    });
    assert!(top_row(&buffer, 80).contains("Decision: Send back bundle r1"));
    assert_eq!(
        inside(&buffer, 80, 24),
        rows(&[
            "Needs you > send back bundle r1 | pick the items to fix | 1 pending",
            "Each picked item returns to taken with the same holder. Items you do not pick",
            "stay contributed.",
            "",
            "> [x] #b310 test held by test (Mina) in C19ae",
            "  [ ] #4f2a dev held by dev (Kira) in C7d01",
            "  [ ] #09cc docs held by docs (Joon) in C5e22",
            "",
            "Reason (up to 4 KiB):",
            "  The 0 case needs its own timeout check. Please add it to the test report.",
            "",
            "The reason names the holders of the picked items: test (Mina). Their agents",
            "are woken with it, as with any message that names them.",
            "Your name goes on this and the whole room sees it.",
            "Actions become live 500 ms after first paint.",
            "",
            "",
            "",
            "",
            "",
            "",
            "[Space] Pick  [t] Write reason  [y] Send back  [Esc] Back",
        ])
    );
}

#[test]
fn the_send_back_step_at_60x16() {
    let (view, ask) = (bundle(), picking());
    let buffer = frame(60, 16, |area, buf| {
        paint_bundle(&view, &ask, &chrome(), 0, area, buf);
    });
    assert_eq!(
        inside(&buffer, 60, 16),
        rows(&[
            "Needs you > send back bundle r1 | pick the items to fix |",
            "1 pending",
            "Each picked item returns to taken with the same holder.",
            "Items you do not pick stay contributed.",
            "> [x] #b310 test held by test (Mina) in C19ae",
            "  [ ] #4f2a dev held by dev (Kira) in C7d01",
            "  [ ] #09cc docs held by docs (Joon) in C5e22",
            "Reason (up to 4 KiB):",
            "  The 0 case needs its own timeout check. Please add it to",
            "  the test report.",
            "The reason names the holders of the picked items: test",
            "(Mina). Their agents are woken with it, as with any",
            "message that names them.",
            "[Space] Pick  [t] Write reason  [y] Send back  [Esc] Back",
        ])
    );
}

#[test]
fn the_disagreement_frame_at_80x24() {
    let (view, ask) = (disagreement(), DisagreementAsk::default());
    let buffer = frame(80, 24, |area, buf| {
        paint_disagreement(&view, &ask, &chrome(), 0, area, buf);
    });
    assert!(top_row(&buffer, 80).contains("Decision: Decide disagreement"));
    assert_eq!(
        inside(&buffer, 80, 24),
        rows(&[
            "Needs you > decide disagreement | item #4f2a | 1 pending",
            "Members posted different positions. You decide. No agent decides and nothing",
            "is voted. Positions are listed in the order they arrived.",
            "",
            "> ( ) C91fa design (Pearl) 12:33 body 1 KB, not fetched",
            "      │ Name it --retry-count: it says what the number counts.",
            "  ( ) Cd2c8 dev (Kira) 12:35 body 1 KB, not fetched",
            "      │ Name it --retries: it matches the other flags.",
            "  ( ) Neither: write the decision in your own words (up to 240 bytes)",
            "",
            "Mediator's summary, 12:36 (not a decision): dev (Kira)",
            "",
            "Choosing a position records it as the outcome with your name on it. The room",
            "sees it. The members who posted positions are not woken by the decision.",
            "Actions become live 500 ms after first paint.",
            "",
            "",
            "",
            "",
            "",
            "",
            "[j/k] Select  [Space] Choose  [r] Read body  [m] Summary  [Esc] Later",
        ])
    );
}

#[test]
fn the_disagreement_frame_at_60x16() {
    let (view, ask) = (disagreement(), DisagreementAsk::default());
    let buffer = frame(60, 16, |area, buf| {
        paint_disagreement(&view, &ask, &chrome(), 0, area, buf);
    });
    assert_eq!(
        inside(&buffer, 60, 16),
        rows(&[
            "Needs you > decide disagreement | item #4f2a | 1 pending",
            "Members posted different positions. You decide. No agent",
            "decides and nothing is voted. Positions are listed in the",
            "order they arrived.",
            "> ( ) C91fa design (Pearl) 12:33 body 1 KB, not fetched",
            "      │ Name it --retry-count: it says what the number",
            "      │ counts.",
            "  ( ) Cd2c8 dev (Kira) 12:35 body 1 KB, not fetched",
            "      │ Name it --retries: it matches the other flags.",
            "  ( ) Neither: write the decision in your own words (up to",
            "      240 bytes)",
            "Mediator's summary, 12:36 (not a decision): dev (Kira)",
            "[j/k] Select  [Space] Choose  [r] Read body  [m] Summary",
            "[Esc] Later",
        ])
    );
}

// ── What each frame says and refuses ───────────────────────────────────────────────────────

fn text(page: &Page) -> String {
    page.body.join("\n")
}

#[test]
fn accept_is_offered_only_with_a_candidate_and_only_after_a_choice() {
    let mut view = conflict();
    let mut ask = ConflictAsk::default();
    let page = conflict_page(&view, &ask, &chrome(), 78, false);
    assert!(text(&page).contains("Accept C7d01 as the resolution"));
    // Nothing is chosen, so `y` decides nothing.
    assert!(page.rail.iter().all(|(_, what)| what != "Decide"));
    assert_eq!(
        conflict_command(&view, &mut ask, RoomCmd::Confirm),
        Step::Nothing
    );

    view.resolution = None;
    let mut ask = ConflictAsk::default();
    let page = conflict_page(&view, &ask, &chrome(), 78, false);
    assert!(!text(&page).contains("Accept"), "{}", text(&page));
    assert_eq!(conflict_options(&view), [ConflictOption::KeepBoth]);
    assert!(page.rail.iter().all(|(_, what)| !what.starts_with("Read")));
    assert_eq!(
        conflict_command(&view, &mut ask, RoomCmd::Toggle),
        Step::Changed
    );
    assert_eq!(
        conflict_command(&view, &mut ask, RoomCmd::Confirm),
        Step::Send(Sent::Conflict(ConflictOption::KeepBoth))
    );
}

#[test]
fn the_conflict_choice_follows_the_row_and_later_writes_nothing() {
    let view = conflict();
    let mut ask = ConflictAsk::default();
    assert_eq!(
        conflict_command(&view, &mut ask, RoomCmd::Down),
        Step::Changed
    );
    assert_eq!(
        conflict_command(&view, &mut ask, RoomCmd::Down),
        Step::Nothing
    );
    conflict_command(&view, &mut ask, RoomCmd::Toggle);
    assert_eq!(
        conflict_command(&view, &mut ask, RoomCmd::Confirm),
        Step::Send(Sent::Conflict(ConflictOption::KeepBoth))
    );
    conflict_command(&view, &mut ask, RoomCmd::Up);
    conflict_command(&view, &mut ask, RoomCmd::Toggle);
    assert_eq!(
        conflict_command(&view, &mut ask, RoomCmd::Confirm),
        Step::Send(Sent::Conflict(ConflictOption::Accept))
    );
    assert_eq!(
        conflict_command(&view, &mut ask, RoomCmd::Later),
        Step::Later
    );
}

#[test]
fn a_conflict_already_decided_can_only_be_closed_and_names_who_decided() {
    let mut view = conflict();
    view.decided = Some(DecidedBy {
        who: "Kira (creator)".to_owned(),
    });
    let mut ask = ConflictAsk::default();
    let page = conflict_page(&view, &ask, &chrome(), 78, false);
    assert!(
        text(&page)
            .contains("That decision was already made by Kira (creator). Nothing was changed."),
        "{}",
        text(&page)
    );
    assert_eq!(page.rail, [("Esc".to_owned(), "Close".to_owned())]);
    for cmd in [RoomCmd::Toggle, RoomCmd::Confirm, RoomCmd::Down] {
        assert_eq!(conflict_command(&view, &mut ask, cmd), Step::Nothing);
    }
    assert_eq!(
        conflict_command(&view, &mut ask, RoomCmd::Later),
        Step::Later
    );
}

#[test]
fn bundle_warnings_never_block_accept() {
    let mut view = bundle();
    view.not_in = vec!["#09cc".to_owned()];
    view.undecided = vec!["C3a7c and C0b4e".to_owned()];
    view.lines[1].stale = true;
    let mut ask = BundleAsk::default();
    let page = bundle_page(&view, &ask, &chrome(), 78, false);
    let shown = text(&page);
    assert!(
        shown.contains("Not in this bundle: #09cc. Conflicts not decided: C3a7c and C0b4e."),
        "{shown}"
    );
    assert!(
        shown.contains("Warning: C19ae is no longer the live contribution of #b310."),
        "{shown}"
    );
    assert!(page.rail.iter().any(|(_, what)| what == "Accept"));
    assert_eq!(
        bundle_command(&view, &mut ask, RoomCmd::Confirm),
        Step::Send(Sent::AcceptBundle)
    );
}

#[test]
fn only_the_latest_revision_can_be_acted_on() {
    let mut view = bundle();
    view.replaced_by = Some(2);
    let mut ask = BundleAsk::default();
    let page = bundle_page(&view, &ask, &chrome(), 78, false);
    assert!(text(&page).contains("Replaced by r2. Nothing was changed."));
    assert_eq!(page.rail, [("Esc".to_owned(), "Close".to_owned())]);
    assert_eq!(
        bundle_command(&view, &mut ask, RoomCmd::Confirm),
        Step::Nothing
    );
    assert!(!ask.can_accept(&view));
    ask.open_send_back();
    ask.toggle();
    ask.start_writing();
    ask.type_char('x');
    ask.stop_writing();
    assert!(
        !ask.can_send_back(&view),
        "no send-back of a replaced revision"
    );
    assert_eq!(bundle_command(&view, &mut ask, RoomCmd::Later), Step::Later);
}

#[test]
fn a_send_back_needs_an_item_and_a_reason_and_picks_nothing_for_the_operator() {
    let view = bundle();
    let mut ask = BundleAsk::default();
    // `y` on the overview is accept; the send-back step starts with nothing picked.
    ask.open_send_back();
    assert!(ask.picked.is_empty() && ask.reason.is_empty());
    let sendable = |ask: &BundleAsk| {
        bundle_page(&view, ask, &chrome(), 78, false)
            .rail
            .iter()
            .any(|(_, what)| what == "Send back")
    };
    assert!(!sendable(&ask));
    assert_eq!(
        bundle_command(&view, &mut ask, RoomCmd::Confirm),
        Step::Nothing
    );

    // A reason alone is not enough.
    ask.start_writing();
    for c in "Fix it".chars() {
        assert!(ask.type_char(c));
    }
    ask.stop_writing();
    assert!(!sendable(&ask));
    // An item alone is not enough either.
    let mut only_item = BundleAsk::default();
    only_item.open_send_back();
    only_item.toggle();
    assert!(!sendable(&only_item));
    // Both are.
    ask.toggle();
    assert!(sendable(&ask));
    ask.down(&view);
    ask.down(&view);
    ask.toggle();
    assert_eq!(
        bundle_command(&view, &mut ask, RoomCmd::Confirm),
        Step::Send(Sent::SendBack {
            items: vec![0, 2],
            reason: "Fix it".to_owned()
        })
    );
    // A reason of spaces is no reason.
    let mut blank = BundleAsk::default();
    blank.open_send_back();
    blank.toggle();
    blank.start_writing();
    blank.type_char(' ');
    blank.stop_writing();
    assert!(!blank.can_send_back(&view));
}

#[test]
fn while_the_reason_is_written_every_key_is_text() {
    let view = bundle();
    let mut ask = BundleAsk::default();
    ask.open_send_back();
    ask.toggle();
    ask.start_writing();
    // `y` is a letter of the reason, never a confirmation, and `Esc` only stops writing.
    for cmd in [
        RoomCmd::Confirm,
        RoomCmd::Toggle,
        RoomCmd::Up,
        RoomCmd::Down,
    ] {
        assert_eq!(bundle_command(&view, &mut ask, cmd), Step::Nothing);
    }
    assert!(ask.type_char('y'));
    assert_eq!(ask.reason, "y");
    let page = bundle_page(&view, &ask, &chrome(), 78, false);
    assert_eq!(page.rail, [("Esc".to_owned(), "Stop writing".to_owned())]);
    assert_eq!(
        bundle_command(&view, &mut ask, RoomCmd::Later),
        Step::Changed
    );
    assert!(!ask.writing);
    // `Esc` outside writing goes back a step, and a second one leaves.
    assert_eq!(
        bundle_command(&view, &mut ask, RoomCmd::Later),
        Step::Changed
    );
    assert_eq!(ask.step, BundleStep::Overview);
    assert_eq!(bundle_command(&view, &mut ask, RoomCmd::Later), Step::Later);
}

#[test]
fn the_reason_stops_at_4_kib_counted_in_bytes() {
    let mut ask = BundleAsk::default();
    ask.open_send_back();
    ask.start_writing();
    for _ in 0..REASON_MAX_BYTES {
        assert!(ask.type_char('a'));
    }
    assert!(!ask.type_char('a'), "the 4097th byte is refused");
    assert_eq!(ask.reason.len(), 4096);
    ask.reason.truncate(4095);
    assert!(!ask.type_char('é'), "two bytes do not fit in one");
    assert!(ask.type_char('b'));
    // A control character is never text.
    ask.backspace();
    assert!(!ask.type_char('\u{1b}') && !ask.type_char('\n'));
}

#[test]
fn a_disagreement_lists_positions_in_arrival_order_with_no_tally() {
    let view = disagreement();
    let page = disagreement_page(&view, &DisagreementAsk::default(), &chrome(), 78, false);
    let shown = text(&page);
    let first = shown.find("C91fa").unwrap();
    let second = shown.find("Cd2c8").unwrap();
    assert!(
        first < second,
        "arrival order, not alphabetical or by author"
    );
    assert!(shown.contains("(not a decision)"));
    assert!(
        shown
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains("nothing is voted"),
        "{shown}"
    );
    for count in ["supporter", "tally", "votes", "2 of", "most"] {
        assert!(!shown.contains(count), "{count}: {shown}");
    }
    assert!(shown.contains("not woken by the decision"));
}

#[test]
fn a_position_or_own_words_is_decided_only_when_whole() {
    let view = disagreement();
    let mut ask = DisagreementAsk::default();
    assert_eq!(
        disagreement_command(&view, &mut ask, RoomCmd::Confirm),
        Step::Nothing
    );
    disagreement_command(&view, &mut ask, RoomCmd::Down);
    disagreement_command(&view, &mut ask, RoomCmd::Toggle);
    assert_eq!(
        disagreement_command(&view, &mut ask, RoomCmd::Confirm),
        Step::Send(Sent::Disagreement(DisagreementOutcome::Pick(1)))
    );
    // Own words: chosen, but empty words decide nothing.
    disagreement_command(&view, &mut ask, RoomCmd::Down);
    disagreement_command(&view, &mut ask, RoomCmd::Toggle);
    assert_eq!(
        disagreement_command(&view, &mut ask, RoomCmd::Confirm),
        Step::Nothing
    );
    ask.start_writing(&view);
    assert!(ask.writing);
    // While the words are typed `y` is a letter.
    assert_eq!(
        disagreement_command(&view, &mut ask, RoomCmd::Confirm),
        Step::Nothing
    );
    for c in "Keep --retries".chars() {
        assert!(ask.type_char(c));
    }
    assert_eq!(
        disagreement_command(&view, &mut ask, RoomCmd::Later),
        Step::Changed
    );
    assert_eq!(
        disagreement_command(&view, &mut ask, RoomCmd::Confirm),
        Step::Send(Sent::Disagreement(DisagreementOutcome::OwnWords(
            "Keep --retries".to_owned()
        )))
    );
    assert_eq!(
        disagreement_command(&view, &mut ask, RoomCmd::Later),
        Step::Later
    );
}

#[test]
fn own_words_stop_at_240_bytes_counted_in_bytes() {
    let view = disagreement();
    let mut ask = DisagreementAsk {
        cursor: 2,
        ..DisagreementAsk::default()
    };
    ask.choose();
    ask.start_writing(&view);
    for _ in 0..OWN_WORDS_MAX_BYTES {
        assert!(ask.type_char('a'));
    }
    assert!(!ask.type_char('a'), "the 241st byte is refused");
    ask.words.truncate(239);
    assert!(!ask.type_char('é'), "two bytes do not fit in one");
    assert!(ask.type_char('b'));
    assert_eq!(ask.words.len(), 240);
    assert!(!ask.type_char('c'));
    // The count the frame shows is bytes.
    ask.stop_writing();
    let page = disagreement_page(&view, &ask, &chrome(), 78, false);
    assert!(text(&page).contains(&format!("Your words ({} of 240 bytes):", ask.words.len())));
}

#[test]
fn another_hosts_words_stay_inside_their_rows() {
    let mut view = conflict();
    view.a.label = "C3\u{1b}[2J\u{202e}a7c".to_owned();
    view.shared = vec!["x\u{7}\nNeeds you > decide conflict".to_owned()];
    view.resolution.as_mut().unwrap().summary = "ok\u{9b}\n[y] Decide  [Esc] Later".to_owned();
    for (width, height) in [(80, 24), (60, 16)] {
        let page = conflict_page(
            &view,
            &ConflictAsk::default(),
            &chrome(),
            usize::from(width) - 2,
            height <= 20,
        );
        let buffer = frame(width, height, |area, buf| paint(&page, 0, area, buf));
        let cells: String = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .map(|(x, y)| buffer[(x, y)].symbol().to_owned())
            .collect();
        for bad in ['\u{1b}', '\u{202e}', '\u{7}', '\u{9b}'] {
            assert!(!cells.contains(bad), "{width}x{height} paints {bad:?}");
        }
        // No hostile text starts a row of its own or poses as the rail.
        for row in page.body.iter().skip(1) {
            assert!(!row.starts_with("Needs you >"), "{row:?}");
            assert!(!row.trim_start().starts_with("[y] Decide"), "{row:?}");
        }
        assert!(!page.rail.iter().any(|(key, _)| key == "y"));
    }
}

#[test]
fn every_row_fits_and_nothing_is_lost_at_either_size() {
    let chrome = chrome();
    let pages = |width: usize, compact: bool| {
        let mut choosing = DisagreementAsk {
            cursor: 2,
            ..DisagreementAsk::default()
        };
        choosing.choose();
        choosing.start_writing(&disagreement());
        for c in "Keep --retries because it matches the other flags".chars() {
            choosing.type_char(c);
        }
        vec![
            conflict_page(
                &conflict(),
                &ConflictAsk::default(),
                &chrome,
                width,
                compact,
            ),
            bundle_page(&bundle(), &BundleAsk::default(), &chrome, width, compact),
            bundle_page(&bundle(), &picking(), &chrome, width, compact),
            disagreement_page(
                &disagreement(),
                &DisagreementAsk::default(),
                &chrome,
                width,
                compact,
            ),
            disagreement_page(&disagreement(), &choosing, &chrome, width, compact),
        ]
    };
    for (w, h) in [(80_u16, 24_u16), (60, 16)] {
        let width = usize::from(w) - 2;
        for page in pages(width, h <= COMPACT_HEIGHT) {
            for row in &page.body {
                assert!(
                    crate::adapters::tui::text_geometry::cells(row) <= width,
                    "{w}x{h} {}: {row:?}",
                    page.title
                );
            }
            for row in rail_rows(&page.rail, width) {
                assert!(
                    crate::adapters::tui::text_geometry::cells(&row) <= width,
                    "{row:?}"
                );
            }
            // Every sentence of the page is on screen at some scroll.
            let seen = all_text(&page, w, h);
            for row in &page.body {
                assert!(
                    seen.contains(row.trim_end()),
                    "{w}x{h} {}: {row:?}",
                    page.title
                );
            }
        }
    }
}
