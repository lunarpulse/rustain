//! What a replayed decision may act on (story 28.1 review F1, F2, F3).
//!
//! A decision of the replay is the operator's say-so, so it is bound, when the card is first
//! seen, to the writer that showed it (the port's incarnation and lease) and to the card as it
//! was (kind, identity and digest). The port still judges every vote itself; this is the replay
//! refusing to vote at all on anything but what it observed. A card that changes under the
//! operator's hands (an invite's limit) is observed again, explicitly, by the scene; the
//! replay never adopts a change on its own.

use super::provider::{RequestKind, Seen};
use crate::adapters::run_port::{Decision, PortState};

/// A card as the replay saw it: where, on which writer, and what it showed.
#[derive(Debug, Clone)]
pub(super) struct Bound {
    pub pane: String,
    pub incarnation: String,
    pub lease: u64,
    pub decision: Decision,
}

impl Bound {
    /// Bind to the card in front on `state`, if there is one.
    pub(super) fn observe(pane: &str, state: &PortState) -> Option<Self> {
        state.decision.clone().map(|decision| Self {
            pane: pane.to_owned(),
            incarnation: state.incarnation.clone(),
            lease: state.lease,
            decision,
        })
    }
}

/// What the port shows now, against what was observed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Standing {
    /// The very card, on the very writer: vote on it.
    Same(Decision),
    /// Nothing is in front yet (a card is rendered again after a key); look again.
    Absent,
    /// Not the writer or not the card that was observed: the vote is not made.
    Changed(String),
}

/// Judge `state` against what `bound` observed.
pub(super) fn judge_binding(bound: &Bound, state: &PortState) -> Standing {
    if state.incarnation != bound.incarnation || state.lease != bound.lease {
        return Standing::Changed(format!(
            "{} is not the writer the card was seen on",
            bound.pane
        ));
    }
    match &state.decision {
        None => Standing::Absent,
        Some(now) if *now == bound.decision || same_card(now, &bound.decision) => {
            Standing::Same(now.clone())
        }
        Some(now) => Standing::Changed(format!(
            "the {} card in front of {} is not the one that was awaited",
            now.kind, bound.pane
        )),
    }
}

/// The same card: kind, identity and digest. What it offers or whether its keys are live is
/// the port's to judge; what it says is not allowed to change.
fn same_card(now: &Decision, was: &Decision) -> bool {
    now.kind == was.kind && now.id == was.id && now.digest == was.digest
}

/// The two panes of a pairing must show the same three words and the same comparison before
/// either votes: a difference means the link is not the one both were given.
///
/// # Errors
/// Either card carries no words, or the words differ.
pub(super) fn pairing_words_agree(theirs: &Decision, ours: &Decision) -> Result<(), String> {
    match (&theirs.words, &ours.words) {
        (Some(a), Some(b)) if a == b => Ok(()),
        (Some(_), Some(_)) => Err(
            "the two panes of the pairing show different words; neither was answered".to_owned(),
        ),
        _ => Err("a pairing card shows no words; neither was answered".to_owned()),
    }
}

/// How many model turns were asked of any actor: the room scenes ask none.
pub(super) fn model_turns(seen: &[Seen]) -> usize {
    seen.iter()
        .filter(|entry| entry.kind == RequestKind::Turn)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::run_port::Answer;

    fn card(id: &str, digest: &str) -> Decision {
        Decision {
            kind: "room_invite".into(),
            id: id.into(),
            digest: digest.into(),
            armed: true,
            answers: vec![Answer::No],
            typing: false,
            words: None,
        }
    }

    fn state(incarnation: &str, lease: u64, decision: Option<Decision>) -> PortState {
        PortState {
            incarnation: incarnation.into(),
            lease,
            decision,
            queued: 0,
            released: false,
        }
    }

    fn bound() -> Bound {
        Bound::observe("test", &state("aa", 3, Some(card("invite-1", "d0")))).expect("a card")
    }

    #[test]
    fn the_same_card_on_the_same_writer_is_voted_on_even_when_its_keys_come_alive() {
        let mut now = card("invite-1", "d0");
        now.armed = false;
        now.typing = true;
        assert_eq!(
            judge_binding(&bound(), &state("aa", 3, Some(now.clone()))),
            Standing::Same(now)
        );
    }

    #[test]
    fn another_writer_incarnation_or_lease_is_never_voted_on() {
        for (incarnation, lease) in [("bb", 3), ("aa", 4), ("aa", 0)] {
            let seen = state(incarnation, lease, Some(card("invite-1", "d0")));
            assert!(
                matches!(judge_binding(&bound(), &seen), Standing::Changed(_)),
                "{incarnation} {lease}"
            );
        }
    }

    #[test]
    fn a_card_rewritten_under_the_same_identity_is_not_adopted() {
        // The limit shown on an invite changes its digest: the scene must observe it again.
        let seen = state("aa", 3, Some(card("invite-1", "d1")));
        assert!(matches!(
            judge_binding(&bound(), &seen),
            Standing::Changed(_)
        ));
        let other = state("aa", 3, Some(card("invite-2", "d0")));
        assert!(matches!(
            judge_binding(&bound(), &other),
            Standing::Changed(_)
        ));
    }

    #[test]
    fn a_card_that_is_not_in_front_yet_is_waited_for_and_not_refused() {
        assert_eq!(
            judge_binding(&bound(), &state("aa", 3, None)),
            Standing::Absent
        );
    }

    #[test]
    fn a_pairing_is_answered_only_when_both_panes_show_the_same_words() {
        let mut ours = card("pair", "x");
        ours.kind = "pair".into();
        let mut theirs = ours.clone();
        ours.words = Some("amber fox river".into());
        theirs.words = Some("amber fox river".into());
        assert!(pairing_words_agree(&theirs, &ours).is_ok());
        theirs.words = Some("amber fox lake".into());
        assert!(pairing_words_agree(&theirs, &ours).is_err());
        theirs.words = None;
        assert!(pairing_words_agree(&theirs, &ours).is_err());
    }

    #[test]
    fn only_a_model_turn_counts_as_a_request_to_a_model() {
        let entry = |kind| Seen {
            actor: "design".into(),
            n: 1,
            kind,
            turn: 0,
            matched: false,
            tool_results: 0,
            peer_blocks: Vec::new(),
            handed_over: Vec::new(),
        };
        assert_eq!(model_turns(&[]), 0);
        assert_eq!(model_turns(&[entry(RequestKind::HealthCheck)]), 0);
        assert_eq!(
            model_turns(&[entry(RequestKind::HealthCheck), entry(RequestKind::Turn)]),
            1
        );
    }
}
