//! What the pack tells a person, in its two modes (story 26.7 slice 4d; the story's UX block).
//!
//! **Replay** (`rustain try`) plays the scenes on this machine with the run's own scripted
//! provider. It says, before anything else, what the reader will see in each window, what is
//! recorded and what is real, and it says that a replay is not a setup benchmark.
//!
//! **Live** (`rustain try --mode live`) is the by-hand journey on two hosts with the
//! operator's own provider (AC6). It starts nothing, reads no configuration and spends
//! nothing: it prints the pages to follow, and, when an observer's record is piped in, the
//! UX block that record measures. The operator's provider is only ever used by the
//! operator's own rustains, on their own hosts, never by this command.

use std::fmt::Write as _;

use super::catalog::{Catalog, PackUseError, Selection};
use super::ledger::{Measure, parse_observed};

/// D-108's reference size of the shipped-set binary, in bytes. Reported, never gated.
pub const SIZE_REFERENCE_BYTES: u64 = 41_943_040;

/// The window each viewer shows, what a person reads in it, what is recorded and what is real.
#[must_use]
pub fn replay_banner(actors: &[&str]) -> String {
    let mut text = String::new();
    text.push_str("rustain try: a replay on this machine\n\n");
    text.push_str(
        "What you will see. Open one terminal per window below; each shows one rustain's \
         real screen, read-only. Nothing you type there reaches the run, and the run waits \
         until every window is open.\n",
    );
    for actor in actors {
        let _ = writeln!(text, "  rustain try --pane {actor}");
    }
    text.push_str("  rustain try --hq and rustain try --srv are the same views of hq and srv.\n\n");
    text.push_str(
        "What is recorded. The model replies are recorded: each scene's page lists them. \
         Both rustains say REPLAY in their status row while they run, and a decision the \
         run makes for them is marked the same way. A reply that does not match the script \
         stops the run with a scene error; nothing is made up.\n\n",
    );
    text.push_str(
        "What is real. Two rustain daemons, a closed relay, the pairing with its two \
         verified votes, the relay's admission, the conversation tools and their \
         permissions, all on loopback, with no provider key, no account and no other state \
         of yours: everything the run makes lives in one directory and is removed when it \
         ends.\n\n",
    );
    text.push_str(
        "A replay is not a setup benchmark. It is scripted, on one machine, with nobody \
         typing; its times say nothing about how long first contact takes by hand. For that, \
         follow the pages with your own provider: rustain try --mode live.\n",
    );
    text
}

/// What the room replay says before it starts: the windows to open, one per actor and the
/// console, what is recorded and what is real.
#[must_use]
pub fn room_replay_banner(actors: &[&str]) -> String {
    let mut text = String::new();
    text.push_str("rustain try --room: a replay of the room scenes on this machine\n\n");
    text.push_str(
        "What you will see. Open one terminal per window below; each shows one rustain's \
         real screen, read-only. Nothing you type there reaches the run, and the run waits \
         until every window of the actors is open. The console is the scene list.\n",
    );
    for actor in actors {
        let _ = writeln!(text, "  rustain try --pane {actor}");
    }
    text.push_str("  rustain try --pane console\n\n");
    text.push_str(
        "What is recorded. Nothing is asked of a model in these scenes, so there is no model \
         reply to record and no spend: a figure the console or a pane shows is marked \
         (recorded). Every rustain says REPLAY in its status row, and a decision the run makes \
         for an operator is marked the same way.\n\n",
    );
    text.push_str(
        "What is real. One rustain per actor, a closed relay, the pairing of each actor with \
         dev with its two verified votes, the rooms switch (each actor starts with rooms off \
         and the scene turns them on through the rustain's own card), the invites and their \
         answers, all on loopback, with no provider key, no account and no other state of \
         yours: everything the run makes lives in one directory and is removed when it ends.\n\n",
    );
    text.push_str(
        "Same playbook, live: rustain try --room --playbook prints what to do by hand on \
         three machines.\n",
    );
    text
}

/// What the room replay says when it starts actors a later scene names: the extra windows.
#[must_use]
pub fn room_window_line(actors: &[&str]) -> String {
    let mut text = String::from("A new rustain joins now. Open a second window for it:");
    for actor in actors {
        let _ = write!(text, "\n  rustain try --pane {actor}");
    }
    text
}

/// What is said about the size of this executable, against D-108's reference. A fact, not
/// a gate.
#[must_use]
pub fn size_line(bytes: u64) -> String {
    let delta = i128::from(bytes) - i128::from(SIZE_REFERENCE_BYTES);
    format!(
        "this executable: {bytes} bytes; D-108's reference is {SIZE_REFERENCE_BYTES} bytes \
         ({delta:+} bytes). Reported only: there is no size gate, and this is the file as it \
         stands, not a stripped copy."
    )
}

/// The live page: every scene to follow, by hand, in order, with what to do, see and prove.
///
/// # Errors
/// The pack is invalid or the scene is not in it.
pub fn live_pages(selection: Selection) -> Result<String, PackUseError> {
    let catalog = Catalog::embedded().map_err(|error| PackUseError::Invalid(error.clone()))?;
    let plan = catalog.plan(selection).map_err(PackUseError::Unknown)?;
    let mut text = String::new();
    text.push_str("rustain try --mode live: the by-hand journey\n\n");
    text.push_str(
        "This follows the scene pages on two hosts that each run rustain installed, with the \
         provider you chose on each. Nothing here is scripted: the replies are the \
         provider's, neither rustain says REPLAY, and you make no manual configuration edit, \
         restart or pull. This command starts nothing and spends nothing; it only prints the \
         pages and measures the record of an observer.\n\n",
    );
    text.push_str(
        "Conversation is off by default on each host. The pairing is where you turn it on, for \
         that peer only: where the three words are compared, answer `t` instead of `y` (on srv, \
         type `t`; on hq, press `t`): the words match, and your agent and that peer may talk. \
         The answer is recorded in a private conversation directory under your user data \
         directory (not in your configuration or workspace, so you edit no file), a plain \
         `y` records nothing, a rule you wrote in your profile for the same peer wins, and \
         `rustain peer revoke` ends it with the pairing. The key replaces `y`, \
         so it is no extra action for the observer to count. It also means your agent and \
         that peer may talk without a second sender-consent card for its conversation \
         messages; `rustain peer ping` and every tool permission card still ask. \
         `rustain team untrust <peer>` takes back only that skipped card (its messages \
         ask again); `rustain peer revoke` ends everything.\n\n",
    );
    text.push_str(
        "The observer writes one line for each thing a person does, as it is done (a command, \
         a daemon start, an attach, a paste, a question, a confirmation, a consent, a retry), \
         failed inputs included, with a monotonic time in seconds:\n  \
         action<TAB>SECONDS<TAB>hq|srv<TAB>ACTION<TAB>worked|failed\n  \
         asked<TAB>THREAD/MESSAGE        HQ's ask, when it was made\n  \
         answered<TAB>SECONDS<TAB>THREAD/MESSAGE   the answered receipt\n\
         ACTION is command, start, attach, paste, question, confirmation, consent, retry or \
         queued. Each side's first successful `start` and first successful `attach` are \
         reported apart, not counted; a failed or repeated one is counted. `queued` is the \
         opening of a queued card (`Ctrl+X q`, then Enter): it is reported apart, never \
         counted, and only ever `worked` (answering the card is a counted action). The limits \
         are srv 3 counted actions, hq 4, and under 300 s from the first line, starts \
         included.\n\
         Then pipe it in: rustain try --mode live < record.txt\n\n",
    );
    for scene in &plan {
        let page = catalog
            .render_live_page(scene.id)
            .map_err(PackUseError::Unknown)?;
        text.push_str(&page);
        text.push('\n');
    }
    Ok(text)
}

/// The UX block for an observer's record, and whether it is a pass.
///
/// # Errors
/// The record is not in the format the page describes.
pub fn ux_block(record: &str) -> Result<(String, bool), String> {
    let observed = parse_observed(record)?;
    let measure = Measure::of(&observed);
    Ok((measure.block(), measure.met()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_replay_says_what_is_seen_recorded_and_real_and_that_it_is_not_a_benchmark() {
        let banner = replay_banner(&["hq", "srv"]);
        for needed in [
            "rustain try --pane hq",
            "rustain try --pane srv",
            "REPLAY",
            "What is recorded",
            "What is real",
            "not a setup benchmark",
        ] {
            assert!(banner.contains(needed), "{needed}: {banner}");
        }
    }

    #[test]
    fn the_size_is_reported_against_the_reference_and_never_gated() {
        assert!(size_line(SIZE_REFERENCE_BYTES + 10).contains("(+10 bytes)"));
        assert!(size_line(SIZE_REFERENCE_BYTES - 4).contains("(-4 bytes)"));
    }

    #[test]
    fn the_live_pages_carry_no_scripted_reply_and_the_ux_block_follows_the_record() {
        let pages = live_pages(Selection::Journey).expect("pages");
        assert!(pages.contains("Scene 2"));
        assert!(!pages.contains("Recorded model replies"));
        assert!(pages.contains("starts nothing and spends nothing"));
        let (block, met) =
            ux_block("action\t0\tsrv\tcommand\tworked\nasked\tt1/m1\nanswered\t30\tt1/m1\n")
                .expect("record");
        assert!(met && block.contains("result:      met"), "{block}");
        assert!(ux_block("nonsense").is_err());
    }

    #[test]
    fn the_ux_block_reports_starts_and_queued_cards_apart_with_both_limits() {
        let record = "action\t0\tsrv\tstart\tworked\naction\t1\tsrv\tattach\tworked\n\
                      action\t2\tsrv\tcommand\tworked\naction\t3\tsrv\tconsent\tworked\n\
                      action\t4\tsrv\tqueued\tworked\naction\t5\tsrv\tconfirmation\tworked\n\
                      action\t6\thq\tstart\tworked\naction\t7\thq\tattach\tworked\n\
                      action\t8\thq\tpaste\tworked\naction\t9\thq\tconsent\tworked\n\
                      action\t10\thq\tquestion\tworked\naction\t11\thq\tconfirmation\tworked\n\
                      asked\tt1/m1\nanswered\t120\tt1/m1\n";
        let (block, met) = ux_block(record).expect("record");
        assert!(met, "{block}");
        for needed in [
            "srv actions: 3 (at most 3",
            "hq actions:  4 (at most 4",
            "srv apart:    first start 1, first attach 1, queued cards opened 1",
            "hq  apart:    first start 1, first attach 1, queued cards opened 0",
        ] {
            assert!(block.contains(needed), "{needed}: {block}");
        }
        // One more counted action on srv is a miss that names srv's limit.
        let (block, met) = ux_block(&format!("action\t0\tsrv\tretry\tfailed\n{record}")).unwrap();
        assert!(!met && block.contains("srv needed 4"), "{block}");
    }
}
