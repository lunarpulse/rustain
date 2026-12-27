//! The contribution reader (Story 28.3): fetching a body from the member that produced it, and
//! reading it once the host says it matches its hash.
//!
//! The door never holds a body it was not given by its own host after the host verified size
//! and hash: it asks (`Fetch`), watches the state in the view (`not fetched`, `fetching`,
//! `matches`, `unavailable`, `mismatch`), and only then asks for the text (`ReadBody`). Nothing
//! of a body that does not match is ever shown. The text is another member's: it goes through
//! the record's inert filter into `│ ` rows, under a line that says a matching hash does not
//! make it true.

use super::paint::Sheet;
use super::say::Expect;
use super::words::{inert, wrap};
use super::{Notice, Room, RoomDoor};
use crate::adapters::daemon::protocol::ClientFrame;
use crate::adapters::shared_room::{BodyState, EntryHash, RoomAction, RoomRefusal, RoomView};
use crate::adapters::tui::keymap::KeyHints;
use crate::adapters::tui::keymap::table_room::RoomCmd;
use crate::adapters::tui::room_record::{
    FETCH_PATIENCE_SECS, body_lines, label_for, product_word, size_words,
};
use crate::adapters::tui::text_geometry as geom;

/// An agent reads at most this much of a body, and so `u` shares no more.
pub(super) const MAX_SHARED_BODY_BYTES: u64 = 32 * 1024;

/// The reader open on one contribution.
#[derive(Debug)]
pub(super) struct Reader {
    pub entry: EntryHash,
    /// The text, once the host sent it; `None` while it is on its way.
    pub text: Option<String>,
    pub truncated: bool,
    pub error: Option<String>,
    /// The first line shown.
    pub top: usize,
}

impl RoomDoor {
    /// `Enter` on a contribution: fetch its body, retry a fetch that failed, or read a body that
    /// is here.
    pub(super) fn open_contribution(&mut self) {
        if !self.can_act() {
            return self.say_refusal();
        }
        let Room::In(view) = &self.room else {
            return;
        };
        let Some(work) = self.cursor.selected_contribution(view) else {
            return;
        };
        let (entry, state) = (work.entry, work.body);
        let started = self.cursor.fetch_started(&entry);
        let now = self.now_ms();
        let waited = started.map_or(0, |at| now.saturating_sub(at) / 1000);
        match state {
            BodyState::NotFetched | BodyState::Unavailable | BodyState::Mismatch => {
                self.start_fetch(entry);
            }
            BodyState::Fetching if waited >= FETCH_PATIENCE_SECS => self.start_fetch(entry),
            BodyState::Fetching => {
                let esc = KeyHints::default().label_at(RoomCmd::Close, 1);
                self.notice = Some(Notice::Plain(format!(
                    "Fetching the body. {esc} cancels it."
                )));
            }
            BodyState::Matches => {
                self.reader = Some(Reader {
                    entry,
                    text: None,
                    truncated: false,
                    error: None,
                    top: 0,
                });
                self.act(
                    RoomAction::ReadBody {
                        contribution: entry,
                    },
                    Expect::Body { entry },
                );
            }
            BodyState::Unsupported => {
                self.notice = Some(Notice::Plain(
                    "Body type not supported here: it is kept, and not shown.".to_owned(),
                ));
            }
        }
    }

    pub(super) fn start_fetch(&mut self, entry: EntryHash) {
        let now = self.now_ms();
        self.cursor.start_fetch(entry, now);
        self.act(
            RoomAction::Fetch {
                contribution: entry,
            },
            Expect::Fetch { entry },
        );
    }

    /// `Esc` on a contribution whose body is being fetched: stop waiting for it. False when
    /// there is nothing to cancel, so `Esc` does what it always did.
    pub(super) fn cancel_fetch(&mut self) -> bool {
        let Room::In(view) = &self.room else {
            return false;
        };
        let Some(work) = self.cursor.selected_contribution(view) else {
            return false;
        };
        if work.body != BodyState::Fetching || !self.can_act() {
            return false;
        }
        let entry = work.entry;
        self.cursor.stop_fetch(&entry);
        self.act(
            RoomAction::CancelFetch {
                contribution: entry,
            },
            Expect::Cancel,
        );
        self.notice = Some(Notice::Plain("Stopped fetching the body.".to_owned()));
        true
    }

    /// What the host answered to a fetch or a cancel: the view that follows says where the body
    /// stands; a refusal is told and the wait ends.
    pub(super) fn fetch_answered(
        &mut self,
        expected: &Expect,
        refused: Option<RoomRefusal>,
    ) -> bool {
        match (expected, refused) {
            (Expect::Fetch { entry }, Some(reason)) => {
                self.cursor.stop_fetch(entry);
                self.notice = Some(Notice::Refused(reason));
            }
            (Expect::Cancel, Some(reason)) => self.notice = Some(Notice::Refused(reason)),
            // The text of a body is answered by its own frame; only a refusal comes this way.
            (Expect::Body { entry }, Some(reason)) => {
                if let Some(reader) = &mut self.reader
                    && reader.entry == *entry
                {
                    reader.error = Some(reason.words().to_owned());
                }
            }
            (Expect::Body { .. }, None) => {}
            (Expect::Fetch { .. } | Expect::Cancel, None) => {}
            _ => return false,
        }
        true
    }

    /// The text of a body arrived: the answer to the read is no longer owed, and the reader
    /// open on it shows the text.
    pub(super) fn body_arrived(&mut self, entry: &EntryHash, text: &str, truncated: bool) {
        if let Some(at) = self
            .expect
            .iter()
            .position(|owed| matches!(owed, Expect::Body { entry: held } if held == entry))
        {
            self.expect.remove(at);
        }
        let Some(reader) = &mut self.reader else {
            return;
        };
        if reader.entry == *entry {
            reader.text = Some(text.to_owned());
            reader.truncated = truncated;
        }
    }

    /// One key while the reader is open.
    pub(super) fn reader_key(&mut self, cmd: RoomCmd) {
        let Some(reader) = &mut self.reader else {
            return;
        };
        match cmd {
            RoomCmd::Close => self.reader = None,
            RoomCmd::Up => reader.top = reader.top.saturating_sub(1),
            RoomCmd::Down => {
                let lines = reader
                    .text
                    .as_deref()
                    .map_or(0, |text| body_lines(text).len());
                reader.top = (reader.top + 1).min(lines.saturating_sub(1));
            }
            RoomCmd::Share => {
                let entry = reader.entry;
                self.share_contribution(&entry);
            }
            _ => {}
        }
    }

    /// `u` on a contribution: share its body with the agent, at most 32 KiB of it.
    pub(super) fn share_contribution(&mut self, entry: &EntryHash) {
        if !self.can_act() {
            return self.say_refusal();
        }
        let Room::In(view) = &self.room else {
            return;
        };
        let Some(work) = view.contributions.iter().find(|work| work.entry == *entry) else {
            return;
        };
        if work.body != BodyState::Matches {
            self.notice = Some(Notice::Plain(
                "Nothing to share yet: fetch the body first.".to_owned(),
            ));
        } else if work.size > MAX_SHARED_BODY_BYTES {
            self.notice = Some(Notice::Plain(format!(
                "Too large to share: the body is {} and your agent reads at most 32 KB.",
                size_words(work.size)
            )));
        } else if self.cursor.all_shared(&[*entry]) {
            self.act(
                RoomAction::Unshare,
                Expect::Share {
                    entries: Vec::new(),
                },
            );
        } else {
            self.act(
                RoomAction::Share {
                    entries: vec![*entry],
                },
                Expect::Share {
                    entries: vec![*entry],
                },
            );
        }
    }

    /// The opener's answer to a proposal: close the discussion, or keep it open. One frame.
    pub(crate) fn answer_discussion(&mut self, item: EntryHash, proposal: EntryHash, kept: bool) {
        if !self.can_act() {
            return;
        }
        self.act(
            RoomAction::CloseDiscussion {
                item,
                proposal: Some(proposal),
                kept,
            },
            Expect::Discussion { kept, proposal },
        );
        self.answered.insert(proposal);
    }

    /// The reader as a sheet.
    pub(super) fn reader_sheet(
        &self,
        view: &RoomView,
        reader: &Reader,
        keys: &KeyHints,
        width: usize,
        height: usize,
    ) -> Sheet {
        let work = view
            .contributions
            .iter()
            .find(|work| work.entry == reader.entry);
        let who = work.map_or_else(
            || "an agent".to_owned(),
            |work| label_for(view, &work.author, None, None),
        );
        let item = work.map_or_else(String::new, |work| inert(&work.item_label, 12));
        let label = work.map_or_else(String::new, |work| inert(&work.label, 12));
        let mut head = vec![format!(
            "Room > {} > Item {item} > Contribution {label}",
            inert(&view.name, 40)
        )];
        if let Some(work) = work {
            head.extend(wrap(
                &format!(
                    "{who} | to {item} | {} | {} text | Body matches its hash",
                    product_word(&work.product),
                    size_words(work.size)
                ),
                width,
            ));
        }
        head.extend(wrap(
            "From that member's agent, unverified. A matching hash does not make it true.",
            width,
        ));
        let mut rows: Vec<String> = Vec::new();
        match (&reader.text, &reader.error) {
            (_, Some(error)) => rows.extend(wrap(error, width)),
            (None, None) => rows.push("Loading...".to_owned()),
            (Some(text), None) => {
                for line in body_lines(text) {
                    let mut pieces = geom::wrap_hard(&line, width.saturating_sub(2).max(8));
                    if pieces.is_empty() {
                        pieces.push("");
                    }
                    rows.extend(pieces.into_iter().map(|piece| format!("│ {piece}")));
                }
            }
        }
        // The window: what the box holds after the head and the two rail rows.
        let room = height.saturating_sub(4 + head.len() + 2).max(3);
        let top = reader.top.min(rows.len().saturating_sub(1));
        let below = rows.len().saturating_sub(top + room);
        let mut body: Vec<String> = rows.into_iter().skip(top).take(room).collect();
        if below > 0 {
            body.push(format!(
                "{below} more lines below. [{}] Scroll",
                keys.label_at(RoomCmd::Down, 1)
            ));
        } else if reader.truncated {
            body.push("The rest of the body is not shown here.".to_owned());
        }
        let rail = vec![
            format!(
                "[{}/{}] Scroll  {} Share",
                keys.label_at(RoomCmd::Down, 1),
                keys.label_at(RoomCmd::Up, 1),
                keys.rail(RoomCmd::Share),
            ),
            super::paint::rail(keys, &[(RoomCmd::Close, "Back")]),
        ];
        Sheet {
            title: "Contribution",
            head,
            foot: Vec::new(),
            body,
            focus: None,
            focus_end: None,
            rail,
        }
    }
}
