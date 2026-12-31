//! The attached writer's pairing control, client side (Story 26.2).

use tokio::sync::mpsc;

use crate::adapters::daemon::protocol::{ClientFrame, PairAction, PairSecret};

/// The attached writer's pairing control: its acts are frames the daemon judges at
/// dispatch on every frame (same host, current writer), and the daemon's state
/// frames are the only thing that updates the card.
pub(super) struct AttachedPairControl {
    pub(super) frames: mpsc::UnboundedSender<ClientFrame>,
}

impl crate::adapters::tui::pair_ui::PairControl for AttachedPairControl {
    fn open(&mut self, token: &str, talk: bool) -> Result<(), crate::domain::models::PairEnding> {
        self.frames
            .send(ClientFrame::Pair {
                action: PairAction::Open {
                    link: PairSecret::new(token.to_owned()),
                    talk,
                },
            })
            .map_err(|_| crate::domain::models::PairEnding::Failed {
                detail: "The daemon connection is gone.".to_owned(),
            })
    }

    fn vote(&mut self, yes: bool, decision: u64) -> bool {
        self.frames
            .send(ClientFrame::Pair {
                action: PairAction::Vote { yes, decision },
            })
            .is_ok()
    }

    fn vote_talk(&mut self, decision: u64) -> bool {
        self.frames
            .send(ClientFrame::Pair {
                action: PairAction::VoteTalk { decision },
            })
            .is_ok()
    }

    fn poll(&mut self) -> Option<Option<crate::domain::models::PairView>> {
        None
    }

    fn watch(&mut self, link: &str) -> bool {
        let link = crate::adapters::share::LinkText::from_pasted(link.to_owned());
        let action = crate::adapters::daemon::protocol::ShareAction::Open { link };
        self.frames.send(ClientFrame::ShareAct { action }).is_ok()
    }
}
