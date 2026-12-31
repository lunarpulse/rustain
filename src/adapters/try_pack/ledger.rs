//! What a run records and what a person measures (story 26.7 slice 4d).
//!
//! Two ledgers, neither holding any text of a request, a screen, a link or a decision:
//!
//! * [`RunLedger`] is the replay's own: one row per scene that ran (held, or why not), and
//!   the counts and receipts of the provider's requests ([`Receipt`]: an ask's `queued`,
//!   `admitted` and `answered`, each decided by ids the product itself sent).
//! * [`Measure`] is the by-hand journey (AC6): an observer's list of actions with their
//!   side, outcome and monotonic time, reduced to the UX block. The observer's list is the
//!   only input; nothing here is hard-coded or invented.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

use super::provider::{RequestKind, Seen};

// ─── the replay's ledger ────────────────────────────────────────────────────

/// How one scene ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SceneOutcome {
    /// Every step happened and the scene proved what it says.
    Held,
    /// A step did not happen; the reason names the step, never a request's text.
    DidNotHold(String),
}

/// One scene's row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneRow {
    pub id: u8,
    pub name: String,
    /// What the scene proves, in the page's own words.
    pub proves: String,
    pub outcome: SceneOutcome,
    /// Steps that were performed.
    pub steps: usize,
}

impl SceneRow {
    /// The line that says what the scene proved, or why it did not hold.
    #[must_use]
    pub fn line(&self) -> String {
        match &self.outcome {
            SceneOutcome::Held => format!(
                "scene {} {}: held ({} steps). Proved: {}",
                self.id, self.name, self.steps, self.proves
            ),
            SceneOutcome::DidNotHold(reason) => format!(
                "scene {} {}: DID NOT HOLD after {} steps. {reason}",
                self.id, self.name, self.steps
            ),
        }
    }
}

/// The receipts of one ask, from the ids in the provider's ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Receipt {
    /// HQ's model was told the ask was handed over (its tool result named the handle).
    pub queued: bool,
    /// The other side's model was asked with that message in its request.
    pub admitted: bool,
    /// HQ's model was asked again with a reply to that message, and got its scripted turn.
    pub answered: bool,
    /// How many distinct replies to that ask the asker's model was shown.
    pub replies: usize,
}

impl Receipt {
    /// All three receipts, in order.
    #[must_use]
    pub fn complete(self) -> bool {
        self.queued && self.admitted && self.answered
    }
}

fn turns_of<'a>(seen: &'a [Seen], actor: &'a str) -> impl Iterator<Item = &'a Seen> {
    seen.iter()
        .filter(move |entry| entry.actor == actor && entry.kind == RequestKind::Turn)
}

/// The receipts of the ask `handle` (`THREAD/MESSAGE`) made by `asker` of `answerer`.
#[must_use]
pub fn receipt(seen: &[Seen], asker: &str, answerer: &str, handle: &str) -> Receipt {
    let message = handle.rsplit('/').next().unwrap_or(handle);
    let turns = |actor| turns_of(seen, actor);
    Receipt {
        queued: turns(asker).any(|entry| entry.handed_over.iter().any(|handed| handed == handle)),
        admitted: turns(answerer).any(|entry| {
            entry
                .peer_blocks
                .iter()
                .any(|block| block.message == message)
        }),
        answered: turns(asker).any(|entry| {
            entry.matched
                && entry
                    .peer_blocks
                    .iter()
                    .any(|block| block.intent == format!("reply to {message}"))
        }),
        replies: {
            let intent = format!("reply to {message}");
            let mut ids: Vec<&str> = Vec::new();
            for block in turns(asker).flat_map(|entry| entry.peer_blocks.iter()) {
                if block.intent == intent && !ids.contains(&block.message.as_str()) {
                    ids.push(&block.message);
                }
            }
            ids.len()
        },
    }
}

/// Requests of one actor, by count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RequestCount {
    /// Model turns asked for.
    pub turns: usize,
    /// Of those, the ones that got their scripted turn.
    pub matched: usize,
    /// Requests that were not turns (health check, title, probes).
    pub other: usize,
}

/// Count `seen` by actor.
#[must_use]
pub fn count_requests(seen: &[Seen]) -> BTreeMap<String, RequestCount> {
    let mut counts: BTreeMap<String, RequestCount> = BTreeMap::new();
    for entry in seen {
        let count = counts.entry(entry.actor.clone()).or_default();
        if entry.kind == RequestKind::Turn {
            count.turns += 1;
            if entry.matched {
                count.matched += 1;
            }
        } else {
            count.other += 1;
        }
    }
    counts
}

/// What a replay did, scene by scene.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunLedger {
    rows: Vec<SceneRow>,
    receipts: Vec<(String, Receipt)>,
    requests: BTreeMap<String, RequestCount>,
    stimuli: usize,
    overlaps: Vec<String>,
    ended: Option<String>,
}

impl RunLedger {
    /// An overlap was shown: these texts were on one screen while a model request was held.
    pub fn overlap(&mut self, texts: &[String]) {
        self.overlaps.push(texts.join(" + "));
    }
    /// A scene ran.
    pub fn scene(&mut self, row: SceneRow) {
        self.rows.push(row);
    }

    /// An ask's receipts (by its handle's message id, which is an id, never text).
    pub fn ask(&mut self, handle: &str, receipt: Receipt) {
        self.receipts.push((handle.to_owned(), receipt));
    }

    /// The provider's request counts at the end.
    pub fn requests(&mut self, counts: BTreeMap<String, RequestCount>) {
        self.requests = counts;
    }

    /// The runner pressed one key a person would (opening the decision queue).
    pub fn stimulus(&mut self) {
        self.stimuli += 1;
    }

    /// The run ended other than by finishing its plan: a signal, a daemon that exited, a
    /// stop of the provider.
    pub fn ended(&mut self, reason: &str) {
        self.ended = Some(reason.to_owned());
    }

    /// The rows, in the order the scenes ran.
    #[must_use]
    pub fn rows(&self) -> &[SceneRow] {
        &self.rows
    }

    /// Whether every scene held and the run was not cut short.
    #[must_use]
    pub fn held(&self) -> bool {
        self.ended.is_none()
            && !self.rows.is_empty()
            && self
                .rows
                .iter()
                .all(|row| row.outcome == SceneOutcome::Held)
    }

    /// One line per scene: what was proven, or why it did not hold; then [`Self::summary`].
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.rows.iter().map(SceneRow::line).collect();
        lines.extend(self.summary());
        lines
    }

    /// What follows the scene lines: each ask's receipts, the request counts, the queue
    /// presses and why the run ended early.
    #[must_use]
    pub fn summary(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (handle, receipt) in &self.receipts {
            lines.push(format!(
                "ask {handle}: queued {}, admitted {}, answered {}",
                yes_no(receipt.queued),
                yes_no(receipt.admitted),
                yes_no(receipt.answered)
            ));
        }
        for (actor, count) in &self.requests {
            lines.push(format!(
                "{actor}: {} model turns asked for, {} matched the script, {} other requests",
                count.turns, count.matched, count.other
            ));
        }
        for texts in &self.overlaps {
            lines.push(format!(
                "overlap: one screen showed {texts} while the worker's model request was held"
            ));
        }
        if self.stimuli > 0 {
            lines.push(format!(
                "the runner opened the decision queue {} time(s), as a person would",
                self.stimuli
            ));
        }
        if let Some(reason) = &self.ended {
            lines.push(format!("the run ended early: {reason}"));
        }
        lines
    }
}

const fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

// ─── the by-hand journey ────────────────────────────────────────────────────

/// What the observer saw a person do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// `hq` or `srv`.
    pub side: String,
    /// Command or start, paste, question, confirmation, consent or retry.
    pub action: String,
    /// Whether the input worked; a failed input counts too.
    pub worked: bool,
    /// Monotonic time since the observer's clock started.
    pub at: Duration,
}

/// The observer's whole record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observed {
    pub actions: Vec<Observation>,
    /// The ask HQ made, `THREAD/MESSAGE`, with when it was made.
    pub asked: Option<String>,
    /// Answered receipts the observer saw: handle and time.
    pub answers: Vec<(String, Duration)>,
}

const ACTIONS: [&str; 6] = [
    "command",
    "paste",
    "question",
    "confirmation",
    "consent",
    "retry",
];
/// The most actions each side may take, and the time it must stay under.
pub const MAX_ACTIONS: usize = 3;
pub const LIMIT: Duration = Duration::from_secs(300);

/// Read the observer's record. One line each, fields separated by a tab:
/// `action SECONDS SIDE ACTION worked|failed`, `asked HANDLE`, `answered SECONDS HANDLE`.
/// Blank lines and lines starting with `#` are skipped.
///
/// # Errors
/// A line that is not one of those, naming its number.
pub fn parse_observed(text: &str) -> Result<Observed, String> {
    let mut observed = Observed::default();
    for (number, line) in text.lines().enumerate() {
        let number = number + 1;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        let bad = |why: &str| format!("line {number}: {why}");
        let seconds = |field: &str| -> Result<Duration, String> {
            let value: f64 = field
                .parse()
                .map_err(|_| bad("the time is a number of seconds"))?;
            if !value.is_finite() || value < 0.0 {
                return Err(bad("the time is a number of seconds"));
            }
            // A value too large for a duration is not a time either.
            Duration::try_from_secs_f64(value).map_err(|_| bad("the time is too large"))
        };
        match fields.as_slice() {
            ["action", at, side, action, outcome] => {
                if !matches!(*side, "hq" | "srv") {
                    return Err(bad("the side is hq or srv"));
                }
                if !ACTIONS.contains(action) {
                    return Err(bad(
                        "the action is command, paste, question, confirmation, consent or retry",
                    ));
                }
                let worked = match *outcome {
                    "worked" => true,
                    "failed" => false,
                    _ => return Err(bad("the outcome is worked or failed")),
                };
                observed.actions.push(Observation {
                    side: (*side).to_owned(),
                    action: (*action).to_owned(),
                    worked,
                    at: seconds(at)?,
                });
            }
            ["asked", handle] => observed.asked = Some((*handle).to_owned()),
            ["answered", at, handle] => observed.answers.push(((*handle).to_owned(), seconds(at)?)),
            _ => return Err(bad("not an action, asked or answered line")),
        }
    }
    Ok(observed)
}

/// The result the UX block states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// At most three actions each and under 300 s, at HQ's first correlated answer.
    Met,
    /// A limit was passed; says which.
    NotMet(String),
    /// The observer never saw HQ's correlated answer: no result is claimed.
    Incomplete(String),
}

/// The by-hand journey reduced to what the story asks to print.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Measure {
    pub hq_actions: usize,
    pub srv_actions: usize,
    pub elapsed: Option<Duration>,
    pub verdict: Verdict,
}

impl Measure {
    /// Start at the first action on either side; stop at the first answered receipt whose
    /// handle is HQ's ask. An answer to anything else does not stop it, and an action after
    /// the stop is not counted. Every action counts, a failed input and a retry too.
    #[must_use]
    pub fn of(observed: &Observed) -> Self {
        let start = observed.actions.iter().map(|action| action.at).min();
        let stop = observed.asked.as_ref().and_then(|asked| {
            observed
                .answers
                .iter()
                .filter(|(handle, _)| handle == asked)
                .map(|(_, at)| *at)
                .min()
        });
        let counted = |side: &str| {
            observed
                .actions
                .iter()
                .filter(|action| action.side == side && stop.is_none_or(|stop| action.at <= stop))
                .count()
        };
        let (hq_actions, srv_actions) = (counted("hq"), counted("srv"));
        let (Some(start), Some(stop)) = (start, stop) else {
            let why = if observed.asked.is_none() {
                "the observer did not record HQ's ask"
            } else if start.is_none() {
                "the observer recorded no action"
            } else {
                "HQ's correlated answer was not seen"
            };
            return Self {
                hq_actions,
                srv_actions,
                elapsed: None,
                verdict: Verdict::Incomplete(why.to_owned()),
            };
        };
        let elapsed = stop.saturating_sub(start);
        let verdict = if hq_actions > MAX_ACTIONS || srv_actions > MAX_ACTIONS {
            Verdict::NotMet(format!(
                "a side needed more than {MAX_ACTIONS} actions (hq {hq_actions}, srv {srv_actions})"
            ))
        } else if elapsed >= LIMIT {
            Verdict::NotMet(format!(
                "it took {:.1} s, and the limit is under {} s",
                elapsed.as_secs_f64(),
                LIMIT.as_secs()
            ))
        } else {
            Verdict::Met
        };
        Self {
            hq_actions,
            srv_actions,
            elapsed: Some(elapsed),
            verdict,
        }
    }

    /// The UX block, as it is printed.
    #[must_use]
    pub fn block(&self) -> String {
        let mut text = String::from("UX block\n");
        let _ = writeln!(
            text,
            "  hq actions:  {} (at most {MAX_ACTIONS})",
            self.hq_actions
        );
        let _ = writeln!(
            text,
            "  srv actions: {} (at most {MAX_ACTIONS})",
            self.srv_actions
        );
        match self.elapsed {
            Some(elapsed) => {
                let _ = writeln!(
                    text,
                    "  elapsed:     {:.1} s (under {} s)",
                    elapsed.as_secs_f64(),
                    LIMIT.as_secs()
                );
            }
            None => text.push_str("  elapsed:     not measured\n"),
        }
        match &self.verdict {
            Verdict::Met => text.push_str("  result:      met\n"),
            Verdict::NotMet(why) => {
                let _ = writeln!(text, "  result:      not met: {why}");
            }
            Verdict::Incomplete(why) => {
                let _ = writeln!(text, "  result:      incomplete: {why}");
            }
        }
        text
    }

    /// Whether the result is a pass.
    #[must_use]
    pub fn met(&self) -> bool {
        self.verdict == Verdict::Met
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::try_pack::provider::PeerBlockRef;

    fn turn(actor: &str, matched: bool, blocks: &[(&str, &str)], handed: &[&str]) -> Seen {
        Seen {
            actor: actor.to_owned(),
            n: 1,
            kind: RequestKind::Turn,
            turn: 1,
            matched,
            tool_results: 0,
            peer_blocks: blocks
                .iter()
                .map(|(message, intent)| PeerBlockRef {
                    thread: "t1".to_owned(),
                    message: (*message).to_owned(),
                    intent: (*intent).to_owned(),
                })
                .collect(),
            handed_over: handed.iter().map(|h| (*h).to_owned()).collect(),
        }
    }

    #[test]
    fn a_second_reply_to_the_same_ask_is_counted() {
        let handle = "t1/m1";
        let mut seen = vec![
            turn("hq", true, &[], &[handle]),
            turn("srv", true, &[("m1", "ask to the agent")], &[]),
            turn("hq", true, &[("r1", "reply to m1")], &[]),
        ];
        let once = receipt(&seen, "hq", "srv", handle);
        assert!(once.complete());
        assert_eq!(once.replies, 1);
        // The same reply shown again in a later request is still one.
        seen.push(turn("hq", true, &[("r1", "reply to m1")], &[]));
        assert_eq!(receipt(&seen, "hq", "srv", handle).replies, 1);
        // A different message answering the same ask is a second reply.
        seen.push(turn("hq", true, &[("r2", "reply to m1")], &[]));
        assert_eq!(receipt(&seen, "hq", "srv", handle).replies, 2);
    }

    #[test]
    fn a_receipt_needs_the_ask_s_own_ids_at_each_step() {
        let handle = "t1/m1";
        let mut seen = vec![turn("hq", true, &[], &[handle])];
        let first = receipt(&seen, "hq", "srv", handle);
        assert_eq!(
            first,
            Receipt {
                queued: true,
                ..Receipt::default()
            }
        );
        // Another message reaching srv, and a reply to another ask, prove nothing.
        seen.push(turn("srv", true, &[("m2", "ask to the agent")], &[]));
        seen.push(turn("hq", true, &[("m2", "reply to m2")], &[]));
        assert_eq!(receipt(&seen, "hq", "srv", handle), first);
        seen.push(turn("srv", true, &[("m1", "ask to the agent")], &[]));
        seen.push(turn("hq", false, &[("m1", "reply to m1")], &[]));
        assert!(
            !receipt(&seen, "hq", "srv", handle).answered,
            "an answer the script did not accept is not an answer"
        );
        seen.push(turn("hq", true, &[("m1", "reply to m1")], &[]));
        assert!(receipt(&seen, "hq", "srv", handle).complete());
    }

    #[test]
    fn requests_are_counted_by_actor_and_a_run_that_stopped_early_does_not_hold() {
        let mut seen = vec![turn("hq", true, &[], &[]), turn("hq", false, &[], &[])];
        seen.push(Seen {
            kind: RequestKind::HealthCheck,
            ..turn("srv", true, &[], &[])
        });
        let counts = count_requests(&seen);
        assert_eq!(counts["hq"].turns, 2);
        assert_eq!(counts["hq"].matched, 1);
        assert_eq!(counts["srv"].other, 1);

        let mut ledger = RunLedger::default();
        assert!(!ledger.held(), "a run that played nothing proved nothing");
        ledger.scene(SceneRow {
            id: 1,
            name: "pair".into(),
            proves: "two verified votes".into(),
            outcome: SceneOutcome::Held,
            steps: 9,
        });
        assert!(ledger.held());
        assert!(ledger.lines()[0].contains("held (9 steps). Proved: two verified votes"));
        ledger.scene(SceneRow {
            id: 2,
            name: "ask".into(),
            proves: "x".into(),
            outcome: SceneOutcome::DidNotHold("step 4 did not happen in time".into()),
            steps: 3,
        });
        assert!(!ledger.held());
        assert!(ledger.lines()[1].contains("DID NOT HOLD after 3 steps"));
        let mut cut = RunLedger::default();
        cut.scene(SceneRow {
            id: 0,
            name: "set-up".into(),
            proves: "x".into(),
            outcome: SceneOutcome::Held,
            steps: 2,
        });
        cut.ended("interrupted");
        assert!(!cut.held(), "an interrupted run never holds");
    }

    fn at(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    fn journey(actions: &[(&str, f64)], answers: &[(&str, f64)]) -> Observed {
        Observed {
            actions: actions
                .iter()
                .map(|(side, seconds)| Observation {
                    side: (*side).to_owned(),
                    action: "command".to_owned(),
                    worked: true,
                    at: at(*seconds),
                })
                .collect(),
            asked: Some("t1/m1".to_owned()),
            answers: answers
                .iter()
                .map(|(handle, seconds)| ((*handle).to_owned(), at(*seconds)))
                .collect(),
        }
    }

    #[test]
    fn the_measure_passes_at_three_actions_each_and_under_300_seconds() {
        let observed = journey(
            &[
                ("srv", 0.0),
                ("hq", 5.0),
                ("hq", 9.0),
                ("hq", 20.0),
                ("srv", 30.0),
            ],
            &[("t1/m1", 120.0)],
        );
        let measure = Measure::of(&observed);
        assert_eq!((measure.hq_actions, measure.srv_actions), (3, 2));
        assert_eq!(measure.elapsed, Some(at(120.0)));
        assert!(measure.met(), "{}", measure.block());
    }

    #[test]
    fn a_fourth_action_a_retry_or_exactly_300_seconds_is_not_met() {
        let fourth = journey(
            &[("hq", 0.0), ("hq", 1.0), ("hq", 2.0), ("hq", 3.0)],
            &[("t1/m1", 10.0)],
        );
        let measure = Measure::of(&fourth);
        assert!(matches!(measure.verdict, Verdict::NotMet(_)));
        assert!(measure.block().contains("not met"));
        // A failed input counts like any other: a retry is a fourth action.
        let mut retried = journey(&[("hq", 0.0), ("hq", 1.0), ("hq", 2.0)], &[("t1/m1", 10.0)]);
        retried.actions.push(Observation {
            side: "hq".into(),
            action: "retry".into(),
            worked: false,
            at: at(5.0),
        });
        assert!(matches!(Measure::of(&retried).verdict, Verdict::NotMet(_)));
        let exact = journey(&[("hq", 0.0)], &[("t1/m1", 300.0)]);
        assert!(matches!(Measure::of(&exact).verdict, Verdict::NotMet(_)));
        let just_under = journey(&[("hq", 0.0)], &[("t1/m1", 299.9)]);
        assert!(Measure::of(&just_under).met());
    }

    #[test]
    fn only_hq_s_correlated_answer_stops_the_measure_and_without_it_nothing_is_claimed() {
        let unrelated = journey(&[("hq", 0.0)], &[("t9/m9", 10.0)]);
        let measure = Measure::of(&unrelated);
        assert!(matches!(measure.verdict, Verdict::Incomplete(_)));
        assert_eq!(measure.elapsed, None);
        let mut unasked = journey(&[("hq", 0.0)], &[("t1/m1", 10.0)]);
        unasked.asked = None;
        assert!(matches!(
            Measure::of(&unasked).verdict,
            Verdict::Incomplete(_)
        ));
        // An action after the stop is not part of the journey.
        let late = journey(&[("hq", 0.0), ("srv", 50.0)], &[("t1/m1", 10.0)]);
        assert_eq!(Measure::of(&late).srv_actions, 0);
    }

    #[test]
    fn the_observer_s_record_is_read_strictly() {
        let text = "# observer\naction\t0.0\tsrv\tcommand\tworked\naction\t4.5\thq\tpaste\tfailed\n\
                    asked\tt1/m1\nanswered\t60\tt1/m1\n";
        let observed = parse_observed(text).expect("a record");
        assert_eq!(observed.actions.len(), 2);
        assert!(!observed.actions[1].worked);
        assert!(Measure::of(&observed).met());
        for bad in [
            "action\t0\tsrv\tcommand",
            "action\t0\tbob\tcommand\tworked",
            "action\t0\tsrv\tsing\tworked",
            "action\tsoon\tsrv\tcommand\tworked",
            "action\t-1\tsrv\tcommand\tworked",
            "action\t1e30\tsrv\tcommand\tworked",
            "answered\t1e300\tt1/m1",
            "action\tNaN\tsrv\tcommand\tworked",
            "answered\t1",
            "something else",
        ] {
            assert!(parse_observed(bad).is_err(), "{bad:?}");
        }
    }
}
