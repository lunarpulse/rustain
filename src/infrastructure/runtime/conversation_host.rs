//! The standalone TUI's connection for the paired conversation (Story 26.3, slice 6).
//!
//! The conversation lives in the daemon (its mailbox, its link, its writer gate). The
//! standalone TUI has no part of it in its own process, so it asks the daemon the same
//! questions the attached writer does, in the same frames, over a connection of its own: a
//! trusted-local **writer** attach. It is opened only when the operator first opens a
//! conversation (`/talk`), not at start, because holding the writer lease is not free: while
//! this connection holds it, a `rustain daemon attach` elsewhere is read-only, and if another
//! client holds it, this one is refused and says so. The daemon judges every frame at
//! dispatch, so nothing here is a weaker copy of its gate.
//!
//! The connection is a task: frames the front door queued go out, frames the daemon sends
//! that concern the conversation come back through [`HostEvent`]; everything else the daemon
//! streams to a writer (the transcript, approvals for its own turns) is read and dropped, so
//! the connection never backs up and never answers a decision it was not asked.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::adapters::daemon::attach_client::{OneShotAttachError, attach_one_shot_writer};
use crate::adapters::daemon::protocol::{ClientFrame, DaemonFrame, read_frame, write_frame};
use crate::adapters::tui::conversation_ui;
use crate::adapters::tui::roster_client;
use crate::adapters::tui::state::TuiState;

/// After a roster connection ended, how long before the next try (a held writer lease or a
/// stopped daemon is not asked again every tick).
const ROSTER_RETRY: Duration = Duration::from_secs(15);

/// What the connection task reports.
enum HostEvent {
    Frame(DaemonFrame),
    /// The connection is gone or never came up; the sentence says why.
    Down(String),
}

/// The standalone TUI's conversation connection.
pub struct LocalConversationHost {
    workspace: PathBuf,
    runtime: Handle,
    to_daemon: Option<mpsc::UnboundedSender<ClientFrame>>,
    events_tx: mpsc::UnboundedSender<HostEvent>,
    events: mpsc::UnboundedReceiver<HostEvent>,
    /// No roster connection is tried before this instant.
    roster_retry_at: Option<Instant>,
}

fn down_words(error: &OneShotAttachError) -> String {
    match error {
        OneShotAttachError::NoDaemon => {
            "No rustain daemon is running for this workspace, so there is no conversation to open. Nothing was sent."
                .to_owned()
        }
        OneShotAttachError::WriterHeld => {
            "Read-only: another client holds the writer lease, and a conversation is the writer's. Detach it, then try again. Nothing was sent."
                .to_owned()
        }
        other => format!("The daemon could not be reached ({other}). Nothing was sent."),
    }
}

impl LocalConversationHost {
    /// A host for `workspace`, driven from the event loop's tick through `runtime`.
    #[must_use]
    pub fn new(workspace: PathBuf, runtime: Handle) -> Self {
        let (events_tx, events) = mpsc::unbounded_channel();
        Self {
            workspace,
            runtime,
            to_daemon: None,
            events_tx,
            events,
            roster_retry_at: None,
        }
    }

    fn connect(&mut self) -> mpsc::UnboundedSender<ClientFrame> {
        let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<ClientFrame>();
        let events = self.events_tx.clone();
        let workspace = self.workspace.clone();
        self.runtime.spawn(async move {
            let (mut reader, mut writer) = match attach_one_shot_writer(&workspace).await {
                Ok(halves) => halves,
                Err(error) => {
                    let _ = events.send(HostEvent::Down(down_words(&error)));
                    return;
                }
            };
            let reason = loop {
                tokio::select! {
                    frame = frames_rx.recv() => match frame {
                        Some(frame) => {
                            if let Err(error) = write_frame(&mut writer, &frame).await {
                                break format!("The daemon connection was lost ({error}). Nothing more was sent.");
                            }
                        }
                        // The host dropped its end: leave the daemon cleanly.
                        None => {
                            let _ = write_frame(&mut writer, &ClientFrame::Detach).await;
                            return;
                        }
                    },
                    frame = read_frame::<_, DaemonFrame>(&mut reader) => match frame {
                        Ok(Some(
                            frame @ (DaemonFrame::HeldPeerMessages { .. }
                            | DaemonFrame::PeerOwnerResult { .. }
                            | DaemonFrame::Roster { .. }
                            | DaemonFrame::RosterResult { .. }
                            | DaemonFrame::Error(_)),
                        )) => {
                            let _ = events.send(HostEvent::Frame(frame));
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => break "The daemon closed the connection.".to_owned(),
                        Err(crate::adapters::daemon::protocol::FrameError::Json(_)) => {}
                        Err(error) => break format!("The daemon connection was lost ({error})."),
                    },
                }
            };
            let _ = events.send(HostEvent::Down(reason));
        });
        frames_tx
    }

    /// One tick: hand the daemon what the front door queued and give the front door what the
    /// daemon answered. A quiet host (nothing queued, nothing open) opens no connection.
    pub fn pump(&mut self, state: &mut TuiState) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                HostEvent::Frame(DaemonFrame::HeldPeerMessages { outcome }) => {
                    conversation_ui::on_held(state, outcome);
                }
                HostEvent::Frame(DaemonFrame::PeerOwnerResult { outcome }) => {
                    conversation_ui::on_owner(state, outcome);
                }
                HostEvent::Frame(DaemonFrame::Roster { view }) => {
                    roster_client::apply_view(state, view);
                }
                HostEvent::Frame(DaemonFrame::RosterResult { request, outcome }) => {
                    roster_client::on_result(state, request, outcome);
                }
                HostEvent::Frame(DaemonFrame::Error(error)) => {
                    conversation_ui::on_down(state, &format!("The daemon refused: {error}."));
                    self.to_daemon = None;
                }
                HostEvent::Frame(_) => {}
                HostEvent::Down(reason) => {
                    self.to_daemon = None;
                    // The roster is what its connection last said, now marked stale; the
                    // conversation is told only when it was what the connection was for.
                    roster_client::lost(state);
                    self.roster_retry_at = Some(Instant::now() + ROSTER_RETRY);
                    if conversation_ui::wants_connection(state) {
                        conversation_ui::on_down(state, &reason);
                    }
                }
            }
        }
        conversation_ui::tick(state);
        let roster = state.roster.wants_connection();
        if conversation_ui::releases_connection(state) && !roster {
            // Dropping the sender detaches cleanly: the writer lease goes back to the
            // daemon, so an ordinary attach elsewhere is the writer again.
            self.to_daemon = None;
            return;
        }
        let mut frames = conversation_ui::take_outbox(state);
        frames.extend(state.roster.take_outbox());
        let roster_due = roster
            && self.to_daemon.is_none()
            && self.roster_retry_at.is_none_or(|at| Instant::now() >= at);
        if frames.is_empty() && !roster_due {
            return;
        }
        if self.to_daemon.is_none() {
            self.to_daemon = Some(self.connect());
        }
        if let Some(to_daemon) = &self.to_daemon {
            for frame in frames {
                let _ = to_daemon.send(frame);
            }
        }
    }
}
