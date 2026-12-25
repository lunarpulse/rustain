//! The attach client's end of a try-it run's decision port (story 26.7, slice 4c).
//!
//! In a pane started by a run, the run's runner answers the scene's decisions through
//! `adapters::run_port`. This is where the client takes them in: a request is read by the
//! event loop, judged against the card on screen at that moment, and, if it holds, applied
//! as the key a person would press, through the client's own key handler. A process that no
//! run started adopts nothing and this type is inert.
//!
//! The status bar shows REPLAY for the whole life of the pane ([`Replay::active`]), also
//! after the launcher's end is gone.

use crossterm::event::KeyEvent;

use crate::adapters::tui::notification_log::LogFacts;
use crate::adapters::tui::state::TuiState;

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
use crate::adapters::run_port::{self, Pending, RunPort};

/// No build without the relay server and the peer transport has a port.
#[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
type Pending = std::convert::Infallible;

/// The decision port of this client, if a run started it.
pub(super) struct Replay {
    #[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
    port: Option<RunPort>,
    active: bool,
}

impl Replay {
    /// Adopt the port if a run started this process; `writer` is whether this attachment
    /// holds the writer slot. Inside the tokio runtime.
    pub(super) fn adopt(writer: bool) -> Self {
        #[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
        {
            let port = run_port::adopt(writer);
            Self {
                active: port.is_some(),
                port,
            }
        }
        #[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
        {
            let _ = writer;
            Self { active: false }
        }
    }

    /// Whether a run's script answers in this pane: the status bar says REPLAY.
    pub(super) fn active(&self) -> bool {
        self.active
    }

    /// The next request of the launcher; never ready without a port.
    pub(super) async fn next(&mut self) -> Option<Pending> {
        #[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
        {
            match self.port.as_mut() {
                Some(port) => port.next().await,
                None => std::future::pending().await,
            }
        }
        #[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
        {
            std::future::pending().await
        }
    }

    /// The launcher's end is gone: no request will come, the pane still says REPLAY.
    pub(super) fn closed(&mut self) {
        #[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
        {
            self.port = None;
        }
    }

    /// Answer a request about the card on screen now. A decision that holds comes back as
    /// the key to apply at once, before anything else is read.
    pub(super) fn serve(
        &mut self,
        pending: Pending,
        state: &TuiState,
        facts: &LogFacts,
    ) -> Option<KeyEvent> {
        #[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
        {
            let port = self.port.as_mut()?;
            let (offer, queued) = run_port::tui_offer(state, facts);
            let answer = port.serve(pending, offer, queued)?;
            run_port::tui_key(state, facts, answer)
        }
        #[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
        {
            let _ = (state, facts);
            match pending {}
        }
    }
}
