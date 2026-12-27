//! The share door (Story 26.4, slice S1; ADR-26-4-01): the writer's frame for guest links.
//!
//! [`ShareDoor`] is fed by the daemon's `ShareResult` frames and by keys, and sends nothing
//! itself: a key queues the frames to put on the wire, which the host drains with
//! [`ShareDoor::take_outbox`]. It never decides what is true: whether sharing is on, which
//! roles this host offers and which links exist are exactly what the last frames said, and a
//! refusal is shown in the daemon's own words and changes nothing. The only checks it makes
//! itself are the ones that spare a round trip (a role this host does not offer); the daemon
//! decides again.
//!
//! A minted link is the one secret in this frame. It is held in memory for as long as the
//! door is open, painted in the frame and nowhere else, copied only on the writer's key
//! (through the private OSC 52 path, never a file), and forgotten the moment the door closes:
//! no notice, transcript row or debug text carries it. A link that arrives while the door is
//! closed is dropped.
//!
//! Everything the other host or the roster wrote (an audience alias) goes through
//! [`inert`] before it is drawn. Every key text comes from the keymap table.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Borders, Clear, Widget};

use crate::adapters::daemon::protocol::{
    ClientFrame, DaemonFrame, GrantRow, GrantState, ShareAction, ShareOutcome,
};
use crate::adapters::share::{LinkText, Role};
use crate::adapters::tui::clipboard::{ClipboardResult, PRIVATE_COPY_UNAVAILABLE};
use crate::adapters::tui::keymap::model::{CommandId, Context};
use crate::adapters::tui::keymap::render::{rail_compact, rail_key};
use crate::adapters::tui::keymap::table_share::{READ_ONLY, ShareCmd, labelled_key};
use crate::adapters::tui::room_door::{inert, wrap};
use crate::adapters::tui::text_geometry as geom;

/// What every link shows its holder, said in the door before a link is minted.
pub const DISCLOSURE: &str = "A link shows the other host this session's conversation and the names of the tools used, never tool inputs or results.";
/// What every link shows when the next control link is made with the dialogs option: the
/// exact call, not only the names of tools, goes to that one holder.
pub const DISCLOSURE_DIALOGS: &str = "A view link shows the other host this session's conversation and the names of the tools used, and nothing of their inputs or results. A control link with dialogs also shows the exact input of each ordinary call that waits (for a write, its content), and its holder may allow that call once or deny it and answer the agent's choice questions: also a call a later turn raises after something the holder said, and also while no writer is attached here. Elevated calls and consent stay with you.";
/// What a control link adds.
pub const DISCLOSURE_CONTROL: &str =
    "A control link also lets it say things to the agent and stop its current turn.";

/// Longest alias shown for a link's audience.
const ALIAS_CELLS: usize = 24;

/// What the daemon last said about sharing.
struct Facts {
    enabled: bool,
    roles: Vec<Role>,
    grants: Vec<GrantRow>,
}

/// The link a mint just returned: shown once, forgotten when the door closes.
struct Minted {
    link: LinkText,
    grant: GrantRow,
}

/// What this client knows about guest links.
#[derive(Default)]
pub struct ShareDoor {
    open: bool,
    writer: bool,
    /// The paired host picked with `/share <alias>`; `None` lets the daemon choose when only
    /// one is eligible.
    audience: Option<String>,
    facts: Option<Facts>,
    /// The daemon's refusal, in its words.
    refusal: Option<String>,
    /// A sentence of the door's own: what a key did, or could not do and why.
    note: Option<String>,
    minted: Option<Minted>,
    selected: usize,
    /// Whether the next control link may also answer ordinary dialogs.
    dialogs: bool,
    /// The link a first revoke press named; the second press confirms it.
    armed: Option<String>,
    /// A first control-mint press showed its disclosure; the second press mints.
    control_armed: bool,
    outbox: Vec<ClientFrame>,
}

impl std::fmt::Debug for ShareDoor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShareDoor")
            .field("open", &self.open)
            .field("writer", &self.writer)
            .finish_non_exhaustive()
    }
}

fn act(action: ShareAction) -> ClientFrame {
    ClientFrame::ShareAct { action }
}

/// What a link lets its holder read, said where the link is shown.
const MINT_DISCLOSURE: &str = "The holder reads this session's prose and the names of its tools. \
Other parties' messages appear as one fixed sentence; tool inputs and results are never shared.";

/// The same, for a control link made with dialogs.
const MINT_DISCLOSURE_DIALOGS: &str = "The holder reads this session's prose and the names of its tools. \
Other parties' messages appear as one fixed sentence. It also sees the exact input of each ordinary call that waits (for a write, its content), may allow that call once or deny it, and may answer the agent's choice questions, also for a call a later turn raises after something it said and while no writer is attached here. Elevated calls and consent stay with you.";

impl ShareDoor {
    /// Whether the door is on top and owns the keys.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Open the door and ask for the state. `audience` is the alias `/share` was given, if any.
    /// A door that is already open keeps what it shows and asks again.
    pub fn open(&mut self, writer: bool, audience: Option<String>) {
        if !self.open {
            *self = Self::default();
            self.open = true;
        }
        self.writer = writer;
        if audience.is_some() {
            self.audience = audience;
        }
        // A client that only watches cannot list or change links: the daemon would refuse with
        // its own words about the writer, so the door says what is true here instead.
        if writer {
            self.outbox.push(act(ShareAction::Status));
        }
    }

    /// Close the door and forget everything it showed, a link included.
    pub fn close(&mut self) {
        *self = Self::default();
    }

    /// The frames queued since the last call, each to be sent once.
    pub fn take_outbox(&mut self) -> Vec<ClientFrame> {
        std::mem::take(&mut self.outbox)
    }

    /// The link just minted, while the door shows it.
    #[must_use]
    pub fn minted_link(&self) -> Option<&LinkText> {
        self.minted.as_ref().map(|minted| &minted.link)
    }

    /// Copy the link just minted with `copy`, and say what happened without repeating it.
    fn copy(&mut self, copy: impl FnOnce(&str) -> ClipboardResult) {
        let note = match &self.minted {
            None => {
                "No link to copy: a link is shown only once, right after it is minted.".to_owned()
            }
            Some(minted) => match copy(minted.link.expose()) {
                ClipboardResult::Osc52Success => "Link copied to the clipboard.".to_owned(),
                ClipboardResult::FallbackSuccess(_) | ClipboardResult::Failed(_) => {
                    PRIVATE_COPY_UNAVAILABLE.to_owned()
                }
            },
        };
        self.note = Some(note);
    }

    /// Apply one key command. `copy` is the host's way to the terminal's clipboard.
    pub fn on_key(&mut self, cmd: ShareCmd, copy: impl FnOnce(&str) -> ClipboardResult) {
        self.note = None;
        if cmd != ShareCmd::Revoke {
            self.armed = None;
        }
        if cmd != ShareCmd::MintControl {
            self.control_armed = false;
        }
        match cmd {
            ShareCmd::Close => self.close(),
            ShareCmd::TurnOn => self.outbox.push(act(ShareAction::Enable(true))),
            ShareCmd::TurnOff => self.outbox.push(act(ShareAction::Enable(false))),
            ShareCmd::MintView => self.mint(Role::View),
            ShareCmd::MintControl => self.mint(Role::Control),
            ShareCmd::Dialogs => self.dialogs = !self.dialogs,
            ShareCmd::Up => self.selected = self.selected.saturating_sub(1),
            ShareCmd::Down => {
                let last = self
                    .facts
                    .as_ref()
                    .map_or(0, |f| f.grants.len().saturating_sub(1));
                self.selected = (self.selected + 1).min(last);
            }
            ShareCmd::Revoke => self.revoke(),
            ShareCmd::Copy => self.copy(copy),
            ShareCmd::Refresh => self.outbox.push(act(ShareAction::Status)),
        }
    }

    fn mint(&mut self, role: Role) {
        let reason = match &self.facts {
            None => {
                Some("The state of sharing is not known yet. Refresh, then try again.".to_owned())
            }
            Some(facts) if !facts.enabled => Some("Sharing is off. Turn it on first.".to_owned()),
            Some(facts) if !facts.roles.contains(&role) => Some(format!(
                "This host does not offer {} links yet.",
                role.word()
            )),
            Some(_) => None,
        };
        if let Some(reason) = reason {
            self.note = Some(reason);
            return;
        }
        // A control link steers the session of whoever holds it: its disclosure is read first
        // and the second press is the consent.
        if role == Role::Control && !std::mem::replace(&mut self.control_armed, true) {
            let dialogs = if self.dialogs {
                " With dialogs it also sees the exact input of each ordinary call that \
                 waits (for a write, its content) and may allow it once or deny it, and \
                 answer the agent's choice questions, also for a call a later turn raises \
                 after something it said, and while no writer is attached here."
            } else {
                ""
            };
            self.note = Some(format!(
                "Control link: whoever holds it can say things to this session's agent and \
                 stop its turn until you revoke it.{dialogs} Press {} again to mint it. A Say \
                 then a Stop can end your agent's step even where you refuse interrupts.",
                rail_key(Context::ShareDoor, ShareCmd::MintControl)
            ));
            return;
        }
        self.control_armed = false;
        self.outbox.push(act(ShareAction::Mint {
            role,
            dialogs: role == Role::Control && self.dialogs,
            audience: self.audience.clone(),
        }));
    }

    fn revoke(&mut self) {
        let selected = self
            .facts
            .as_ref()
            .and_then(|facts| facts.grants.get(self.selected))
            .map(|grant| grant.link_id.clone());
        let Some(id) = selected else {
            self.note = Some("No link is selected.".to_owned());
            return;
        };
        if self.armed.as_ref() == Some(&id) {
            self.armed = None;
            self.outbox.push(act(ShareAction::Revoke { link_id: id }));
        } else {
            self.note = Some(format!(
                "Revoke link {id}? Press {} again to confirm; any other key keeps it.",
                rail_key(Context::ShareDoor, ShareCmd::Revoke)
            ));
            self.armed = Some(id);
        }
    }

    /// Apply the daemon's answer to a share act. Returns whether it changed what is shown.
    pub fn apply(&mut self, frame: &DaemonFrame) -> bool {
        let DaemonFrame::ShareResult { outcome } = frame else {
            return false;
        };
        if !self.open {
            // Nothing is waiting for it: a link that arrives now is never kept.
            return false;
        }
        match outcome {
            ShareOutcome::Refused { reason } => self.refusal = Some(inert(reason, 300)),
            ShareOutcome::Status {
                enabled,
                roles,
                grants,
                ..
            } => {
                self.refusal = None;
                self.facts = Some(Facts {
                    enabled: *enabled,
                    roles: roles.clone(),
                    grants: grants.clone(),
                });
                self.selected = self.selected.min(grants.len().saturating_sub(1));
                if self
                    .armed
                    .as_ref()
                    .is_some_and(|id| !grants.iter().any(|grant| &grant.link_id == id))
                {
                    self.armed = None;
                }
            }
            ShareOutcome::Minted { link, grant } => {
                self.refusal = None;
                if let Some(facts) = &mut self.facts {
                    facts.grants.retain(|row| row.link_id != grant.link_id);
                    facts.grants.push(grant.clone());
                    self.selected = facts.grants.len() - 1;
                }
                self.minted = Some(Minted {
                    link: link.clone(),
                    grant: grant.clone(),
                });
            }
            ShareOutcome::Revoked { link_id } => {
                self.refusal = None;
                if let Some(facts) = &mut self.facts {
                    facts.grants.retain(|row| &row.link_id != link_id);
                    self.selected = self.selected.min(facts.grants.len().saturating_sub(1));
                }
                if self
                    .minted
                    .as_ref()
                    .is_some_and(|minted| &minted.grant.link_id == link_id)
                {
                    self.minted = None;
                }
                self.note = Some(format!("Link {link_id} is revoked."));
            }
            ShareOutcome::Done => {
                self.refusal = None;
                self.outbox.push(act(ShareAction::Status));
            }
        }
        true
    }

    // ── paint ────────────────────────────────────────────────────────────────

    /// The rows pinned above the list: state, the daemon's words, a note, the link.
    fn head(&self, width: usize) -> Vec<String> {
        if !self.writer {
            return wrap(READ_ONLY, width);
        }
        let mut rows = Vec::new();
        rows.push(match &self.facts {
            None if self.refusal.is_none() => "Reading the state of sharing...".to_owned(),
            None => "Sharing".to_owned(),
            Some(facts) if !facts.enabled => "Sharing is off.".to_owned(),
            Some(facts) if facts.roles.is_empty() => {
                "Sharing is on. This host offers no link yet.".to_owned()
            }
            Some(facts) => {
                let words: Vec<&str> = facts.roles.iter().map(|role| role.word()).collect();
                format!("Sharing is on. Links offered: {}.", words.join(", "))
            }
        });
        for text in [&self.refusal, &self.note].into_iter().flatten() {
            rows.extend(wrap(text, width));
        }
        if self
            .facts
            .as_ref()
            .is_some_and(|facts| facts.roles.contains(&Role::Control))
        {
            rows.push(format!(
                "The next control link may answer ordinary dialogs: {}.",
                if self.dialogs { "yes" } else { "no" }
            ));
        }
        // What a holder reads is said before any mint key is pressed; once a link is minted
        // the rows are the link's.
        if let Some(facts) = self
            .facts
            .as_ref()
            .filter(|f| f.enabled && !f.roles.is_empty() && self.minted.is_none())
        {
            let dialogs = self.dialogs && facts.roles.contains(&Role::Control);
            rows.extend(wrap(
                if dialogs {
                    DISCLOSURE_DIALOGS
                } else {
                    DISCLOSURE
                },
                width,
            ));
            // The note of a control link's first press already says it, and says more.
            if facts.roles.contains(&Role::Control) && !self.control_armed {
                rows.extend(wrap(DISCLOSURE_CONTROL, width));
            }
        }
        if let Some(minted) = &self.minted {
            rows.push(String::new());
            rows.extend(wrap(
                &format!(
                    "New {} link for {}. It is shown once and forgotten when this frame closes:",
                    minted.grant.role.word(),
                    inert(&minted.grant.audience, ALIAS_CELLS)
                ),
                width,
            ));
            rows.extend(wrap(minted.link.expose(), width));
            rows.extend(wrap(
                if minted.grant.dialogs {
                    MINT_DISCLOSURE_DIALOGS
                } else {
                    MINT_DISCLOSURE
                },
                width,
            ));
        }
        rows
    }

    /// One row of the list of links.
    fn grant_row(&self, index: usize, grant: &GrantRow) -> String {
        let marker = if index == self.selected { ">" } else { " " };
        let role = if grant.role == Role::Control && grant.dialogs {
            "control+dialogs"
        } else {
            grant.role.word()
        };
        let state = match grant.state {
            GrantState::Waiting => "waiting",
            GrantState::Active => "connected",
            GrantState::Disconnected => "disconnected",
        };
        format!(
            "{marker} {}  {role}  {}  {state}  {}",
            inert(&grant.link_id, 8),
            inert(&grant.audience, ALIAS_CELLS),
            age(grant.age_ms)
        )
    }

    fn body(&self) -> (Vec<String>, Option<usize>) {
        let mut rows = vec!["Links".to_owned()];
        match self.facts.as_ref().map(|facts| &facts.grants) {
            Some(grants) if !grants.is_empty() => {
                rows.extend(
                    grants
                        .iter()
                        .enumerate()
                        .map(|(index, grant)| self.grant_row(index, grant)),
                );
                (rows, Some(self.selected + 1))
            }
            Some(_) => {
                rows.push("No link yet.".to_owned());
                (rows, None)
            }
            None => (rows, None),
        }
    }

    /// The key items of the rail, in the order a writer reaches for them.
    fn rail(&self) -> Vec<String> {
        let key = |cmd: ShareCmd, label: &str| {
            format!("{} {label}", rail_compact(Context::ShareDoor, cmd))
        };
        let mut items = Vec::new();
        if self.writer {
            match &self.facts {
                Some(facts) if facts.enabled => {
                    items.push(key(ShareCmd::MintView, "View link"));
                    items.push(key(ShareCmd::MintControl, "Control link"));
                    items.push(key(ShareCmd::Dialogs, "Dialogs"));
                    items.push(key(ShareCmd::Revoke, "Revoke"));
                    items.push(key(ShareCmd::TurnOff, "Turn off"));
                }
                Some(_) => items.push(key(ShareCmd::TurnOn, "Turn on")),
                None => {}
            }
        }
        if self.minted.is_some() {
            items.push(key(ShareCmd::Copy, "Copy"));
        }
        if self.writer {
            items.push(key(ShareCmd::Refresh, "Refresh"));
        }
        items.push(format!(
            "[{}] Back",
            labelled_key(Context::ShareDoor, CommandId::Share(ShareCmd::Close))
        ));
        items
    }

    /// Paint the door into `area`: head pinned on top, rail pinned at the bottom, the list of
    /// links scrolling between with the selected one in view.
    pub fn draw(&self, area: Rect, buf: &mut Buffer) {
        if area.width < 4 || area.height < 3 {
            return;
        }
        Clear.render(area, buf);
        let block = Block::default().borders(Borders::ALL).title(" Share ");
        let inner = block.inner(area);
        block.render(area, buf);
        let width = usize::from(inner.width);
        let height = usize::from(inner.height);
        let rail = pack(&self.rail(), width);
        let rail_rows = rail.len().min(height.saturating_sub(1));
        let spare = height - rail_rows;
        let head = self.head(width);
        // The body keeps at least one row: the head gives way, never the list or the rail.
        let head_rows = head.len().min(spare.saturating_sub(1));
        let room = spare - head_rows;
        let (body, focus) = self.body();
        let first = match focus {
            Some(focus) if focus >= room => focus + 1 - room,
            _ => 0,
        };
        let mut y = inner.y;
        for text in head.iter().take(head_rows) {
            buf.set_stringn(inner.x, y, text, width, ratatui::style::Style::default());
            y += 1;
        }
        for text in body.iter().skip(first).take(room) {
            buf.set_stringn(inner.x, y, text, width, ratatui::style::Style::default());
            y += 1;
        }
        let rail_top = inner.y + u16::try_from(spare).unwrap_or(u16::MAX);
        for (row, text) in rail.iter().take(rail_rows).enumerate() {
            let at = rail_top + u16::try_from(row).unwrap_or(u16::MAX);
            buf.set_stringn(inner.x, at, text, width, ratatui::style::Style::default());
        }
    }
}

/// `just now`, `40 s`, `3 min`, `2 h`: how long ago a link was minted.
fn age(age_ms: u64) -> String {
    let seconds = age_ms / 1_000;
    match seconds {
        0..=4 => "just now".to_owned(),
        5..=59 => format!("{seconds} s"),
        60..=3_599 => format!("{} min", seconds / 60),
        _ => format!("{} h", seconds / 3_600),
    }
}

/// Rail items, each kept whole, joined by two spaces into rows of at most `width` cells.
fn pack(items: &[String], width: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for item in items {
        match rows.last_mut() {
            Some(row) if geom::cells(row) + 2 + geom::cells(item) <= width => {
                row.push_str("  ");
                row.push_str(item);
            }
            _ => rows.push(item.clone()),
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::daemon::protocol::ReaderState;
    use crate::adapters::share::{LinkId, LinkSecret, ShareLink};
    use crate::domain::models::PeerId;

    fn link() -> LinkText {
        let peer = PeerId::from_public_key(&[8; 32]).unwrap();
        LinkText::new(&ShareLink::new(
            peer,
            LinkId::from_bytes([0x11; 16]),
            LinkSecret::from_bytes([0x5e; 32]),
        ))
    }

    fn row(id: &str, role: Role, dialogs: bool) -> GrantRow {
        GrantRow {
            link_id: id.to_owned(),
            role,
            dialogs,
            audience: "hq".to_owned(),
            state: GrantState::Waiting,
            age_ms: 125_000,
        }
    }

    fn status(enabled: bool, roles: &[Role], grants: Vec<GrantRow>) -> DaemonFrame {
        DaemonFrame::ShareResult {
            outcome: ShareOutcome::Status {
                enabled,
                roles: roles.to_vec(),
                grants,
                reader: Some(ReaderState::Live),
            },
        }
    }

    fn opened(roles: &[Role], grants: Vec<GrantRow>) -> ShareDoor {
        let mut door = ShareDoor::default();
        door.open(true, None);
        door.take_outbox();
        assert!(door.apply(&status(true, roles, grants)));
        door
    }

    fn actions(door: &mut ShareDoor) -> Vec<ShareAction> {
        door.take_outbox()
            .into_iter()
            .map(|frame| match frame {
                ClientFrame::ShareAct { action } => action,
                other => panic!("not a share act: {other:?}"),
            })
            .collect()
    }

    /// The inner rows of the door painted at `width` x `height`, trailing spaces removed.
    fn screen(door: &ShareDoor, width: u16, height: u16) -> Vec<String> {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        door.draw(area, &mut buf);
        (1..height - 1)
            .map(|y| {
                (1..width - 1)
                    .map(|x| buf[(x, y)].symbol().to_owned())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    fn press(door: &mut ShareDoor, cmd: ShareCmd) {
        door.on_key(cmd, |_| ClipboardResult::Failed(String::new()));
    }

    #[test]
    fn opening_asks_for_the_state_once_and_keeps_the_alias_for_mints() {
        let mut door = ShareDoor::default();
        door.open(true, Some("hq".to_owned()));
        assert!(door.is_open());
        assert!(matches!(
            actions(&mut door).as_slice(),
            [ShareAction::Status]
        ));
        assert!(screen(&door, 60, 16)[0].starts_with("Reading the state"));
        door.apply(&status(true, &[Role::View], Vec::new()));
        press(&mut door, ShareCmd::MintView);
        assert!(matches!(
            actions(&mut door).as_slice(),
            [ShareAction::Mint { role: Role::View, dialogs: false, audience: Some(alias) }] if alias == "hq"
        ));
    }

    #[test]
    fn a_mint_the_host_does_not_offer_sends_nothing_and_says_why() {
        let mut door = ShareDoor::default();
        door.open(true, None);
        door.take_outbox();
        press(&mut door, ShareCmd::MintView);
        assert!(door.take_outbox().is_empty());
        assert!(screen(&door, 80, 24).join("\n").contains("not known yet"));

        door.apply(&status(false, &[Role::View], Vec::new()));
        press(&mut door, ShareCmd::MintView);
        assert!(door.take_outbox().is_empty());
        assert!(
            screen(&door, 80, 24)
                .join("\n")
                .contains("Sharing is off. Turn it on first.")
        );

        door.apply(&status(true, &[], Vec::new()));
        press(&mut door, ShareCmd::MintControl);
        assert!(door.take_outbox().is_empty());
        let text = screen(&door, 80, 24).join("\n");
        assert!(text.contains("does not offer control links yet"), "{text}");

        // The positive control: the same key sends once the host offers the role.
        door.apply(&status(true, &[Role::Control], Vec::new()));
        press(&mut door, ShareCmd::MintControl);
        press(&mut door, ShareCmd::MintControl);
        assert!(matches!(
            actions(&mut door).as_slice(),
            [ShareAction::Mint {
                role: Role::Control,
                ..
            }]
        ));
    }

    #[test]
    fn the_dialogs_option_rides_only_a_control_link() {
        let mut door = opened(&[Role::View, Role::Control], Vec::new());
        press(&mut door, ShareCmd::Dialogs);
        press(&mut door, ShareCmd::MintView);
        press(&mut door, ShareCmd::MintControl);
        press(&mut door, ShareCmd::MintControl);
        let sent = actions(&mut door);
        assert!(matches!(
            sent.as_slice(),
            [
                ShareAction::Mint {
                    role: Role::View,
                    dialogs: false,
                    ..
                },
                ShareAction::Mint {
                    role: Role::Control,
                    dialogs: true,
                    ..
                }
            ]
        ));
        press(&mut door, ShareCmd::Dialogs);
        press(&mut door, ShareCmd::MintControl);
        press(&mut door, ShareCmd::MintControl);
        assert!(matches!(
            actions(&mut door).as_slice(),
            [ShareAction::Mint { dialogs: false, .. }]
        ));
    }

    #[test]
    fn revoke_needs_a_second_press_and_names_only_the_selected_link() {
        let grants = vec![
            row("aaaaaaaa", Role::View, false),
            row("bbbbbbbb", Role::Control, true),
        ];
        let mut door = opened(&[Role::View, Role::Control], grants);
        press(&mut door, ShareCmd::Down);
        press(&mut door, ShareCmd::Revoke);
        assert!(door.take_outbox().is_empty());
        let text = screen(&door, 80, 24).join("\n");
        assert!(text.contains("Revoke link bbbbbbbb?"), "{text}");
        press(&mut door, ShareCmd::Revoke);
        assert!(matches!(
            actions(&mut door).as_slice(),
            [ShareAction::Revoke { link_id }] if link_id == "bbbbbbbb"
        ));

        // Any other key between the presses disarms: the next press asks again.
        press(&mut door, ShareCmd::Revoke);
        press(&mut door, ShareCmd::Up);
        press(&mut door, ShareCmd::Revoke);
        assert!(door.take_outbox().is_empty());
        press(&mut door, ShareCmd::Revoke);
        assert!(matches!(
            actions(&mut door).as_slice(),
            [ShareAction::Revoke { link_id }] if link_id == "aaaaaaaa"
        ));
    }

    #[test]
    fn a_revoked_link_leaves_the_list_and_the_other_stays() {
        let grants = vec![
            row("aaaaaaaa", Role::View, false),
            row("bbbbbbbb", Role::Control, false),
        ];
        let mut door = opened(&[Role::View, Role::Control], grants);
        door.apply(&DaemonFrame::ShareResult {
            outcome: ShareOutcome::Revoked {
                link_id: "aaaaaaaa".to_owned(),
            },
        });
        let text = screen(&door, 80, 24).join("\n");
        assert!(!text.contains("aaaaaaaa  view"), "{text}");
        assert!(text.contains("bbbbbbbb  control"), "{text}");
        assert!(text.contains("Link aaaaaaaa is revoked."), "{text}");
    }

    #[test]
    fn a_minted_link_is_painted_once_copied_on_request_and_forgotten_on_close() {
        let mut door = opened(&[Role::View], Vec::new());
        let sentinel = link();
        door.apply(&DaemonFrame::ShareResult {
            outcome: ShareOutcome::Minted {
                link: sentinel.clone(),
                grant: row("cccccccc", Role::View, false),
            },
        });
        let painted: String = screen(&door, 60, 16).concat();
        assert!(painted.contains(sentinel.expose()), "{painted}");
        assert!(screen(&door, 60, 16).join("\n").contains("cccccccc  view"));

        // Never in the debug text of the door or of the frame it queued.
        assert!(!format!("{door:?}").contains(sentinel.expose()));
        assert!(!format!("{:?}", door.minted_link()).contains(sentinel.expose()));

        let mut copied = None;
        door.on_key(ShareCmd::Copy, |text| {
            copied = Some(text.to_owned());
            ClipboardResult::Osc52Success
        });
        assert_eq!(copied.as_deref(), Some(sentinel.expose()));
        let after_copy = screen(&door, 80, 24).join("\n");
        assert!(after_copy.contains("Link copied to the clipboard."));
        assert!(
            !door
                .note
                .as_deref()
                .unwrap_or_default()
                .contains(sentinel.expose())
        );

        press(&mut door, ShareCmd::Close);
        assert!(!door.is_open());
        assert!(door.minted_link().is_none());
        door.open(true, None);
        door.apply(&status(true, &[Role::View], Vec::new()));
        let again: String = screen(&door, 80, 24).concat();
        assert!(!again.contains(sentinel.expose()));
        door.on_key(ShareCmd::Copy, |_| panic!("nothing is left to copy"));
        assert!(screen(&door, 80, 24).join("\n").contains("shown only once"));
    }

    #[test]
    fn a_copy_that_cannot_use_the_private_path_writes_no_file_and_names_no_text() {
        let mut door = opened(&[Role::View], Vec::new());
        let sentinel = link();
        door.apply(&DaemonFrame::ShareResult {
            outcome: ShareOutcome::Minted {
                link: sentinel.clone(),
                grant: row("cccccccc", Role::View, false),
            },
        });
        door.on_key(ShareCmd::Copy, |_| {
            ClipboardResult::Failed(sentinel.expose().to_owned())
        });
        assert_eq!(door.note.as_deref(), Some(PRIVATE_COPY_UNAVAILABLE));
        door.on_key(ShareCmd::Copy, |_| {
            ClipboardResult::FallbackSuccess("/tmp/clipboard.txt".into())
        });
        assert_eq!(door.note.as_deref(), Some(PRIVATE_COPY_UNAVAILABLE));
    }

    #[test]
    fn a_link_that_arrives_after_the_door_closed_is_dropped() {
        let mut door = ShareDoor::default();
        let changed = door.apply(&DaemonFrame::ShareResult {
            outcome: ShareOutcome::Minted {
                link: link(),
                grant: row("dddddddd", Role::View, false),
            },
        });
        assert!(!changed);
        assert!(door.minted_link().is_none());
    }

    #[test]
    fn a_refusal_is_shown_in_the_daemons_words_made_inert() {
        let mut door = ShareDoor::default();
        door.open(true, None);
        door.apply(&DaemonFrame::ShareResult {
            outcome: ShareOutcome::Refused {
                reason: "Sharing is off.\u{1b}[2J".to_owned(),
            },
        });
        let text = screen(&door, 60, 16).join("\n");
        assert!(text.contains("Sharing is off."), "{text}");
        assert!(!text.contains('\u{1b}'));
    }

    #[test]
    fn done_asks_for_the_state_again() {
        let mut door = opened(&[], Vec::new());
        door.apply(&DaemonFrame::ShareResult {
            outcome: ShareOutcome::Done,
        });
        assert!(matches!(
            actions(&mut door).as_slice(),
            [ShareAction::Status]
        ));
    }

    #[test]
    fn the_80x24_frame_is_exactly_this() {
        let grants = vec![
            row("aaaaaaaa", Role::View, false),
            row("bbbbbbbb", Role::Control, true),
        ];
        let door = opened(&[Role::View, Role::Control], grants);
        let rows = screen(&door, 80, 24);
        assert_eq!(rows[0], "Sharing is on. Links offered: view, control.");
        assert_eq!(
            rows[1],
            "The next control link may answer ordinary dialogs: no."
        );
        assert_eq!(
            rows[2..8],
            [
                "A link shows the other host this session's conversation and the names of the",
                "tools used, never tool inputs or results.",
                "A control link also lets it say things to the agent and stop its current turn.",
                "Links",
                "> aaaaaaaa  view  hq  waiting  2 min",
                "  bbbbbbbb  control+dialogs  hq  waiting  2 min",
            ]
        );
        assert_eq!(rows.len(), 22);
        assert_eq!(
            rows[20],
            "[v] View link  [w] Control link  [d] Dialogs  [x] Revoke  [T] Turn off"
        );
        assert_eq!(rows[21], "[r] Refresh  [Esc] Back");
    }

    #[test]
    fn the_60x16_frame_keeps_the_link_and_the_rail_and_scrolls_the_list() {
        let grants: Vec<GrantRow> = (0..8)
            .map(|n| row(&format!("{n:08}"), Role::View, false))
            .collect();
        let mut door = opened(&[Role::View], grants);
        door.apply(&DaemonFrame::ShareResult {
            outcome: ShareOutcome::Minted {
                link: link(),
                grant: row("99999999", Role::View, false),
            },
        });
        let rows = screen(&door, 60, 16);
        assert_eq!(rows.len(), 14);
        assert!(rows.iter().all(|row| geom::cells(row) <= 58), "{rows:?}");
        // The selected (newest) link is in view and so is the rail.
        assert!(
            rows.iter().any(|row| row.starts_with("> 99999999")),
            "{rows:?}"
        );
        assert!(rows.last().unwrap().contains("Back") || rows[rows.len() - 2].contains("Back"));
        // The whole link is on screen.
        assert!(rows.concat().contains(door.minted_link().unwrap().expose()));
    }

    #[test]
    fn a_read_only_client_is_told_it_only_watches_and_is_never_told_the_writers_words() {
        let mut door = ShareDoor::default();
        door.open(false, None);
        assert!(
            door.take_outbox().is_empty(),
            "nothing is asked of the daemon"
        );
        door.apply(&DaemonFrame::ShareResult {
            outcome: ShareOutcome::Refused {
                reason: "Read-only: writer permission lost.".to_owned(),
            },
        });
        let rows = screen(&door, 80, 24).join("\n");
        assert!(rows.contains("This client only watches."), "{rows}");
        assert!(!rows.contains("writer permission lost"), "{rows}");
        assert!(
            !rows.contains("View link") && !rows.contains("Refresh"),
            "{rows}"
        );
        assert!(rows.contains("Back"));
    }

    #[test]
    fn what_a_holder_reads_is_said_before_any_mint_key_at_both_viewports() {
        let door = opened(&[Role::View, Role::Control], Vec::new());
        for (width, height) in [(80, 24), (60, 16)] {
            let shown = screen(&door, width, height).join(" ");
            for words in [
                "conversation and the names of the tools used",
                "never tool inputs or results",
                "A control link also lets it say things to the agent and stop its current turn",
            ] {
                assert!(
                    shown.contains(words),
                    "{width}x{height} lacks `{words}`: {shown}"
                );
            }
        }
        // A view-only host does not talk about steering it does not offer.
        let door = opened(&[Role::View], Vec::new());
        let shown = screen(&door, 80, 24).join(" ");
        assert!(shown.contains("never tool inputs or results"));
        assert!(!shown.contains("control link also"));
        // Nothing is promised while sharing is off.
        let mut door = ShareDoor::default();
        door.open(true, None);
        door.apply(&status(false, &[Role::View], Vec::new()));
        assert!(
            !screen(&door, 80, 24)
                .join(" ")
                .contains("never tool inputs")
        );
    }

    #[test]
    fn with_dialogs_chosen_the_door_says_what_the_holder_sees_and_may_allow_and_never_says_never() {
        let mut door = opened(&[Role::View, Role::Control], Vec::new());
        press(&mut door, ShareCmd::Dialogs);
        for (width, height) in [(80, 24), (60, 16)] {
            let shown = screen(&door, width, height).join(" ");
            assert!(
                shown.contains("exact input of each ordinary call"),
                "{shown}"
            );
            assert!(!shown.contains("never tool inputs"), "{shown}");
            assert!(!shown.contains("never shared"), "{shown}");
        }
        // The first press of the control key says it again, with what a later turn may raise.
        press(&mut door, ShareCmd::MintControl);
        let shown = screen(&door, 80, 24).join(" ");
        assert!(
            shown.contains("exact input of each ordinary call"),
            "{shown}"
        );
        assert!(
            shown.contains("a call a later turn raises after something it said"),
            "{shown}"
        );
        assert!(shown.contains("while no writer is attached"), "{shown}");
        // A link made with the option says it where the link is shown, once.
        door.apply(&DaemonFrame::ShareResult {
            outcome: ShareOutcome::Minted {
                link: link(),
                grant: row("88888888", Role::Control, true),
            },
        });
        let shown = screen(&door, 80, 24).join(" ");
        assert!(shown.contains("allow that call once or deny it"), "{shown}");
        assert!(!shown.contains("never shared"), "{shown}");
        // Without the option the old words stand.
        let mut plain = opened(&[Role::View, Role::Control], Vec::new());
        plain.apply(&DaemonFrame::ShareResult {
            outcome: ShareOutcome::Minted {
                link: link(),
                grant: row("77777777", Role::Control, false),
            },
        });
        assert!(
            screen(&plain, 80, 24)
                .join(" ")
                .contains("tool inputs and results are never shared")
        );
    }

    #[test]
    fn a_control_mint_shows_its_disclosure_first_and_the_second_press_is_the_consent() {
        let mut door = opened(&[Role::View, Role::Control], Vec::new());
        press(&mut door, ShareCmd::MintControl);
        assert!(
            door.take_outbox().is_empty(),
            "the first press mints nothing"
        );
        let shown = screen(&door, 80, 24).join(" ");
        assert!(shown.contains("whoever holds it can say things"), "{shown}");
        assert!(
            shown.contains(
                "A Say then a Stop can end your agent's step even where you refuse interrupts"
            ),
            "{shown}"
        );
        assert!(shown.contains("Press w again to mint it"), "{shown}");
        // Another key between the presses withdraws the consent.
        press(&mut door, ShareCmd::Up);
        press(&mut door, ShareCmd::MintControl);
        assert!(door.take_outbox().is_empty());
        press(&mut door, ShareCmd::MintControl);
        assert!(matches!(
            actions(&mut door).as_slice(),
            [ShareAction::Mint {
                role: Role::Control,
                ..
            }]
        ));
        // A view link needs no second press.
        press(&mut door, ShareCmd::MintView);
        assert!(matches!(
            actions(&mut door).as_slice(),
            [ShareAction::Mint {
                role: Role::View,
                ..
            }]
        ));
    }
}
