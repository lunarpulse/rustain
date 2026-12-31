//! Inviting a paired agent into a room that already exists (story 28.1, scene 15).
//!
//! `[i]` on the open members block, when the selected row is not an invite that is over,
//! opens a picker of the agents paired with this host that are neither members nor already
//! invited. It is the create form's picker over the same host list; `Space` picks, `Enter`
//! sends one invite per pick on the same path as a create-time invite (the host judges
//! the creator, the lease and the switch again), `Esc` closes it and sends nothing.

use super::{Pending, Room, RoomDoor, words};
use crate::adapters::daemon::protocol::ClientFrame;
use crate::adapters::shared_room::{InviteAction, PairedPeer};
use crate::adapters::tui::keymap::KeyHints;
use crate::adapters::tui::keymap::table_room::RoomCmd;
use crate::domain::models::PeerId;

/// The picker, once opened. `peers` is `None` until the host has answered.
#[derive(Debug, Default)]
pub(super) struct InvitePicker {
    pub peers: Option<Vec<PairedPeer>>,
    pub picked: Vec<bool>,
    pub cursor: usize,
}

impl InvitePicker {
    /// Offer the agents the host listed, minus those the room already knows (members or an
    /// invite sent); picks already made on the same agents stay.
    pub(super) fn offer(&mut self, listed: &[PairedPeer], known: &[PeerId]) {
        let kept: Vec<PeerId> = self.picks();
        let peers: Vec<PairedPeer> = listed
            .iter()
            .filter(|peer| !known.contains(&peer.peer))
            .cloned()
            .collect();
        self.picked = peers.iter().map(|peer| kept.contains(&peer.peer)).collect();
        self.cursor = self.cursor.min(peers.len().saturating_sub(1));
        self.peers = Some(peers);
    }

    fn picks(&self) -> Vec<PeerId> {
        self.peers
            .iter()
            .flatten()
            .zip(&self.picked)
            .filter(|(_, picked)| **picked)
            .map(|(peer, _)| peer.peer.clone())
            .collect()
    }

    /// The rows the members block shows under its own rows.
    pub(super) fn rows(&self, keys: &KeyHints) -> Vec<String> {
        let mut rows =
            vec!["Invite agents paired with you (an invite expires after 24 hours):".to_owned()];
        match &self.peers {
            None => rows.push("Looking for paired agents...".to_owned()),
            Some(peers) if peers.is_empty() => {
                rows.push("No other agent is paired with you.".to_owned());
            }
            Some(peers) => {
                for (index, peer) in peers.iter().enumerate() {
                    rows.push(format!(
                        "{}[{}] {}  remote",
                        if index == self.cursor { "> " } else { "  " },
                        if self.picked.get(index).copied().unwrap_or(false) {
                            "x"
                        } else {
                            " "
                        },
                        words::inert(&peer.alias, 24),
                    ));
                }
            }
        }
        rows.push(format!(
            "{} Pick  {} Invite  [{}] Close",
            keys.rail(RoomCmd::Toggle),
            keys.rail(RoomCmd::Submit),
            keys.label_at(RoomCmd::Close, 1),
        ));
        rows
    }
}

impl RoomDoor {
    /// Open the picker: ask the host which paired agents may be invited.
    pub(super) fn open_invite_picker(&mut self) {
        self.picker = Some(InvitePicker::default());
        self.outbox.push(ClientFrame::RoomInvite {
            action: InviteAction::ListInvitable,
        });
    }

    /// The host listed the invitable agents.
    pub(super) fn offer_invite_picker(&mut self, listed: &[PairedPeer]) {
        let known: Vec<PeerId> = match &self.room {
            Room::In(view) => view.sent.iter().map(|sent| sent.to.clone()).collect(),
            _ => Vec::new(),
        };
        if let Some(picker) = &mut self.picker {
            picker.offer(listed, &known);
        }
    }

    pub(super) fn picker_key(&mut self, cmd: RoomCmd) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        let count = picker.peers.as_ref().map_or(0, Vec::len);
        match cmd {
            RoomCmd::Close => self.picker = None,
            RoomCmd::Up => picker.cursor = picker.cursor.saturating_sub(1),
            RoomCmd::Down => picker.cursor = (picker.cursor + 1).min(count.saturating_sub(1)),
            RoomCmd::Toggle => {
                if let Some(slot) = picker.picked.get_mut(picker.cursor) {
                    *slot = !*slot;
                }
            }
            RoomCmd::Submit => {
                let Some(peers) = picker.peers.clone() else {
                    return;
                };
                let chosen: Vec<PairedPeer> = peers
                    .into_iter()
                    .zip(picker.picked.clone())
                    .filter_map(|(peer, picked)| picked.then_some(peer))
                    .collect();
                if chosen.is_empty() || !self.writer {
                    return;
                }
                self.picker = None;
                for peer in chosen {
                    self.pending
                        .push_back(Pending::Invite(words::inert(&peer.alias, 24)));
                    self.outbox.push(ClientFrame::RoomInvite {
                        action: InviteAction::Invite { peer: peer.peer },
                    });
                }
            }
            _ => {}
        }
    }
}
