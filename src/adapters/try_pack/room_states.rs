//! The four room states of story 28.8, started by `rustain try --room --states` (E28-FR-25,
//! SW-29, UX C17).
//!
//! Each state is the same room as scene 9 leaves it (Kira, Mina and Joon in `auth-flow`) with
//! what happens next done through the writers' own keys and cards, and the creator's machine
//! stopped where the state needs it stopped. The panel only starts a state and judges nothing:
//! what a state shows is each pane's own words, which the run waits for on the pane's screen.
//! A state asks no model, so the replay is recorded replies only, with no key.
//!
//! The acts are data: [`acts`] is the whole of what a state does. The player performs them.

use super::model::RoomChoice;

/// One of the four states of the room that outlives its creator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomState {
    /// The creator is away and a co-operator acts for the room.
    Acting = 1,
    /// The creator and the only co-operator are away.
    Unattended = 2,
    /// The creator left and named a successor.
    Successor = 3,
    /// The creator left and named nobody: the room is a read-only archive.
    Archive = 4,
}

/// Every state, in the order the panel lists them.
pub const ALL: [RoomState; 4] = [
    RoomState::Acting,
    RoomState::Unattended,
    RoomState::Successor,
    RoomState::Archive,
];

impl RoomState {
    /// The state a panel key names: `1` to `4`.
    #[must_use]
    pub const fn from_key(key: u8) -> Option<Self> {
        match key {
            b'1' => Some(Self::Acting),
            b'2' => Some(Self::Unattended),
            b'3' => Some(Self::Successor),
            b'4' => Some(Self::Archive),
            _ => None,
        }
    }

    /// The panel's key for this state.
    #[must_use]
    pub const fn number(self) -> u8 {
        self as u8
    }

    /// The name the console and the run's line give the state.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Acting => "state-acting",
            Self::Unattended => "state-unattended",
            Self::Successor => "state-successor",
            Self::Archive => "state-archive",
        }
    }

    /// The number the run's line gives the state, after the scenes 9 to 15 of the pack.
    #[must_use]
    pub const fn scene_id(self) -> u8 {
        20 + self as u8
    }

    /// The panel's one-line title and what happens.
    const fn panel_row(self) -> (&'static str, &'static str) {
        match self {
            Self::Acting => (
                "Creator offline, a co-operator acting",
                "dev (Kira) stops; test acts",
            ),
            Self::Unattended => ("Unattended", "no co-operator is online"),
            Self::Successor => ("Successor", "Kira leaves, naming test"),
            Self::Archive => ("Archive", "Kira leaves with no successor"),
        }
    }

    /// The windows to watch, as the console's column says them.
    #[must_use]
    pub const fn watch(self) -> &'static str {
        match self {
            Self::Acting | Self::Unattended => "test, docs (dev stops)",
            Self::Successor | Self::Archive => "dev, test, docs",
        }
    }

    /// What the state proves, in the run's own words.
    #[must_use]
    pub const fn proves(self) -> &'static str {
        match self {
            Self::Acting => {
                "With the creator away, a co-operator acts for the room, and every pane says so in its own words."
            }
            Self::Unattended => {
                "With the creator and the only co-operator away, the room is unattended, and the pane that is left says so."
            }
            Self::Successor => {
                "A creator who leaves names a successor, who becomes the creator on the panes that are up."
            }
            Self::Archive => {
                "A creator who leaves naming nobody archives the room: every pane reads it as read-only."
            }
        }
    }

    /// What to look for, for the console.
    #[must_use]
    pub const fn look(self) -> &'static str {
        match self {
            Self::Acting => {
                "the band under the member line: Acting, in test's words (You act for the room) and docs's."
            }
            Self::Unattended => "the band under the member line on docs: Unattended.",
            Self::Successor => "test is the creator on its own pane, and the others read it.",
            Self::Archive => "Archived, read-only, on dev, test and docs.",
        }
    }
}

/// The panel `rustain try --room --states` shows before it starts one.
#[must_use]
pub fn panel() -> String {
    let mut text = String::new();
    text.push_str(
        "rustain try --room --states                             REPLAY: recorded replies\n\n",
    );
    text.push_str("Room states (story 28.8). Each starts the same room in that state.\n\n");
    for state in ALL {
        let (title, what) = state.panel_row();
        text.push_str(&format!("[{}] {title:<41} {what}\n", state.number()));
    }
    text.push_str(
        "\nWatch: every pane shows the state in its own words and from its own view.\n\
         Look for: the band under the member line (Acting, Unattended, Archived) and a \
         record line for each change.\n\n\
         Press 1 to 4 to start a state, or q to leave. The panel only starts a state and \
         judges nothing.\n",
    );
    text
}

/// One thing a state does, for the player to perform. Names are the actors' (`dev`, `test`,
/// `docs`) and the room keys' (`room_members`, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// The actor presses one key of the room's closed key set.
    Key(&'static str, &'static str),
    /// The actor's screen shows this text within the bound (milliseconds).
    Sees(&'static str, &'static str, u64),
    /// The actor's door is closed and opened again, until it shows this text within the bound
    /// (milliseconds); with `true` the members block is opened each time.
    Fresh(&'static str, &'static str, u64, bool),
    /// The actor's pane shows a card of this kind: the decision to answer next.
    Card(&'static str, &'static str),
    /// The actor answers the card it was shown.
    Decide(&'static str, RoomChoice),
    /// The actor's screen does not show this text now.
    Lacks(&'static str, &'static str),
    /// The actor's machine stops: its rustain ends, as when its operator closes the laptop.
    Stop(&'static str),
}

/// How long an absent authority holder takes to be seen absent: a probe every 30 s, and two
/// failed sends.
const ABSENT_MS: u64 = 240_000;
const SHORT_MS: u64 = 15_000;

/// Kira makes Mina a co-operator on her own pane, and Mina's pane says so.
const APPOINT: [Act; 5] = [
    Act::Key("dev", "room_members"),
    Act::Key("dev", "down"),
    Act::Sees("dev", "Make co-operator", SHORT_MS),
    Act::Key("dev", "member_coop"),
    Act::Fresh("test", "Mina (you) co-operator", 60_000, true),
];

/// What the Actions list of `actor` says, read and closed again. The list names every action
/// and why one cannot be taken now.
const fn actions(actor: &'static str, says: &'static str) -> [Act; 3] {
    [
        Act::Key(actor, "room_actions"),
        Act::Sees(actor, says, SHORT_MS),
        Act::Key(actor, "esc"),
    ]
}

/// Kira opens the leave frame and the frame shows the successors.
const LEAVE: [Act; 3] = [
    Act::Key("dev", "room_leave"),
    Act::Card("dev", "room_leave"),
    Act::Sees("dev", "Successor:", SHORT_MS),
];

const CREATOR_OR_COOP: &str = "Invite an agent... unavailable: only the creator or a co-operator";
const READ_ONLY: &str = "Invite an agent... unavailable: the room is read-only";

/// What a state does after the room of scene 9 stands: the state itself, then what each pane
/// that is up says it can and cannot do.
#[must_use]
pub fn acts(state: RoomState) -> Vec<Act> {
    let mut acts: Vec<Act> = Vec::new();
    match state {
        RoomState::Acting => {
            acts.extend(APPOINT);
            acts.extend([
                Act::Stop("dev"),
                Act::Fresh("test", "You act for the room.", ABSENT_MS, false),
                Act::Fresh("docs", "A co-operator acts for the room.", ABSENT_MS, false),
                // The co-operator may invite and remove, and may not change the room's terms
                // or make co-operators; a member may do none of them.
                Act::Lacks("test", "Invite an agent... unavailable"),
            ]);
            acts.extend(actions(
                "test",
                "Room settings: budget, topic unavailable: only the creator changes these",
            ));
            acts.extend(actions("docs", CREATOR_OR_COOP));
        }
        RoomState::Unattended => {
            acts.extend(APPOINT);
            acts.extend([
                Act::Fresh("docs", "Mina co-operator", 60_000, true),
                Act::Stop("dev"),
                Act::Stop("test"),
                Act::Fresh("docs", "Unattended:", ABSENT_MS, false),
            ]);
            acts.extend(actions("docs", CREATOR_OR_COOP));
        }
        RoomState::Successor => {
            acts.extend(LEAVE);
            acts.extend([
                // The first row is the first other member: Mina.
                Act::Key("dev", "space"),
                Act::Sees("dev", "(x)", SHORT_MS),
                // The chosen row is observed again, on the same writer, before the vote.
                Act::Card("dev", "room_leave"),
                Act::Decide("dev", RoomChoice::Confirm),
                Act::Fresh("test", "you are the creator", 90_000, false),
                Act::Fresh("docs", "Mina creator", 90_000, true),
                Act::Fresh("dev", "This copy is read-only.", 90_000, false),
            ]);
            // The new creator may invite, remove and make co-operators; the one who left, and
            // a member, may not.
            acts.push(Act::Lacks("test", "Invite an agent... unavailable"));
            acts.push(Act::Lacks(
                "test",
                "Make or withdraw a co-operator... unavailable",
            ));
            acts.extend(actions("dev", READ_ONLY));
            acts.extend(actions("docs", CREATOR_OR_COOP));
        }
        RoomState::Archive => {
            acts.extend(LEAVE);
            acts.extend([
                // The last row is the explicit choice of no successor.
                Act::Key("dev", "down"),
                Act::Key("dev", "down"),
                Act::Key("dev", "space"),
                Act::Sees("dev", "(x) No successor", SHORT_MS),
                Act::Card("dev", "room_leave"),
                Act::Decide("dev", RoomChoice::Confirm),
                Act::Fresh("dev", "This room is read-only.", 90_000, false),
                Act::Fresh("test", "This room is read-only.", 90_000, false),
                Act::Fresh("docs", "This room is read-only.", 90_000, false),
            ]);
            for actor in ["dev", "test", "docs"] {
                acts.extend(actions(actor, READ_ONLY));
            }
        }
    }
    acts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_keys_one_to_four_name_the_four_states_in_order_and_nothing_else_does() {
        let named: Vec<Option<RoomState>> = (b'0'..=b'5').map(RoomState::from_key).collect();
        assert_eq!(named[0], None);
        assert_eq!(named[1..5], ALL.map(Some));
        assert_eq!(named[5], None);
        for (index, state) in ALL.iter().enumerate() {
            assert_eq!(usize::from(state.number()), index + 1);
        }
        assert_eq!(RoomState::from_key(b'q'), None);
    }

    #[test]
    fn the_panel_lists_every_state_with_its_key_and_says_it_judges_nothing() {
        let text = panel();
        for state in ALL {
            assert!(text.contains(&format!("[{}] ", state.number())), "{text}");
        }
        assert!(text.contains("REPLAY: recorded replies"));
        assert!(text.contains("judges nothing"));
    }

    #[test]
    fn every_key_and_actor_a_state_names_is_one_the_player_knows() {
        let actors = ["dev", "test", "docs"];
        for state in ALL {
            let acts = acts(state);
            assert!(!acts.is_empty());
            for act in acts {
                match act {
                    Act::Key(actor, key) => {
                        assert!(actors.contains(&actor));
                        assert!(
                            crate::adapters::try_pack::model::ROOM_KEYS
                                .iter()
                                .any(|(name, _)| *name == key),
                            "{key} is not a room key"
                        );
                    }
                    Act::Sees(actor, ..)
                    | Act::Lacks(actor, _)
                    | Act::Fresh(actor, ..)
                    | Act::Card(actor, _)
                    | Act::Decide(actor, _)
                    | Act::Stop(actor) => assert!(actors.contains(&actor)),
                }
            }
        }
    }

    #[test]
    fn a_leave_is_observed_again_after_its_choice_and_before_the_vote() {
        for state in [RoomState::Successor, RoomState::Archive] {
            let acts = acts(state);
            let vote = acts
                .iter()
                .position(|act| matches!(act, Act::Decide("dev", _)))
                .expect("a vote");
            let seen_again = acts[..vote]
                .iter()
                .rposition(|act| matches!(act, Act::Card("dev", "room_leave")))
                .expect("the card is observed");
            let chosen = acts[..vote]
                .iter()
                .rposition(|act| matches!(act, Act::Sees("dev", text, _) if text.contains("(x)")))
                .expect("the choice is read");
            assert!(chosen < seen_again, "the vote binds to the card as chosen");
        }
    }

    #[test]
    fn every_state_reads_what_each_pane_that_is_up_can_and_cannot_do() {
        for state in ALL {
            let acts = acts(state);
            let opened = |who: &str| {
                acts.iter()
                    .any(|act| matches!(act, Act::Key(actor, "room_actions") if *actor == who))
            };
            match state {
                RoomState::Acting => assert!(opened("test") && opened("docs")),
                RoomState::Unattended => assert!(opened("docs")),
                RoomState::Successor | RoomState::Archive => {
                    assert!(opened("dev") && opened("docs"));
                }
            }
            if state == RoomState::Archive {
                assert!(opened("test"));
            }
        }
    }

    #[test]
    fn a_stopped_actor_does_nothing_afterwards_and_nobody_leaves_before_the_room_stands() {
        for state in ALL {
            let acts = acts(state);
            let mut stopped: Vec<&str> = Vec::new();
            for act in acts {
                let actor = match act {
                    Act::Key(actor, _)
                    | Act::Sees(actor, ..)
                    | Act::Lacks(actor, _)
                    | Act::Fresh(actor, ..)
                    | Act::Card(actor, _)
                    | Act::Decide(actor, _) => Some(actor),
                    Act::Stop(actor) => {
                        stopped.push(actor);
                        None
                    }
                };
                if let Some(actor) = actor {
                    assert!(!stopped.contains(&actor), "{actor} acts after it stopped");
                }
            }
        }
    }
}
