//! The try-it pack's inert scene catalogs (story 26.7 slice 1, ADR-26-7-01).
//!
//! Scenes are data: one JSON file each, embedded in the executable. Version 1 files
//! live under `assets/try-it/control-centre/scenes/`; the room pack's version 2 files
//! (ADR-26-7-01, Amendment 2) live under `assets/try-it/room/scenes/`. Each pack holds
//! one version. This module loads them, validates a whole pack against its closed schema
//! and the semantic rules, selects what a replay runs, and renders each scene's page.
//! The catalogs start no process, bind no socket and read no workspace file. The same
//! validated [`Catalog`] or [`RoomCatalog`] is what a runner consumes, so a scene is
//! added by adding its file, never by branching on its name.
//!
//! The one command that reaches the catalogs is `rustain try --room --playbook`, which
//! prints the room pack's page ([`try_room`]); no run, live or replay, is part of it.
//!
//! [`OwnedRun`] (slice 2) is the launcher a run is built on: it starts a closed relay and
//! one isolated rustain per named actor, and removes them again. It replays nothing yet and
//! has no command of its own; Linux with the relay server and the peer transport only,
//! refused everywhere else before anything is made.
//!
//! `Pane` / `Panes` (slice 4b) give each actor a writer terminal of its own, a pseudo-terminal
//! with a rustain child that ends with the run, and `Mirror` shows its screen to read-only
//! viewers on a `0600` socket in the run directory; `rustain try --hq`, `--srv` and
//! `--pane NAME` are that viewer. A viewer is shown a model of the screen, never the child's
//! bytes, so what a hostile control sequence can do is bounded by what the child could print.

mod catalog;
mod model;
mod provider;
mod render;
mod room_catalog;
mod run;
mod strict;
mod validate;

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod mirror;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod pty;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod screen;

pub use catalog::{
    Catalog, EMBEDDED_SCENES, PackError, PackIssue, PackUseError, SCENE_EXAMPLE_V1,
    SCENE_SCHEMA_V1, ScenePack, SceneSource, Selection, UnknownScene,
};
pub use model::{
    ALLOWED_KEYS, AWAIT_KINDS, Actor, Await, COMMAND_KINDS, Choice, ContentBlock, INPUT_KINDS,
    Input, MAX_SCENE_ID, MAX_TIMEOUT_MS, Operand, Operation, Persona, Personas, Playbook,
    ROOM_ACTORS, ROOM_AWAIT_KINDS, ROOM_INPUT_KINDS, ROOM_KEYS, ROOM_SCENE_VERSION, ROOM_SIDES,
    RefOperand, RoomActor, RoomAwait, RoomChoice, RoomInput, RoomOperation, RoomPersonas,
    RoomScene, RoomSide, RoomStep, RoomTransfer, SCENE_VERSION, SIDES, Scene, SceneCommand, Side,
    Step, StopReason, Transfer, Turn, Usage,
};
pub use provider::{
    ActorScript, Bindings, CONVERSATION_TOOL, PeerBlockRef, RequestKind, Responder, Seen,
    Stop as ScriptStop, StopCause, scripts_for_room, scripts_for_scenes,
};
pub use room_catalog::{
    EMBEDDED_ROOM_SCENES, ROOM_SCENE_EXAMPLE_V2, ROOM_SCENE_SCHEMA_V2, RoomCatalog, RoomPlan,
    RoomTryError, try_room,
};
pub use run::{OwnedRun, RefusalSink, RunRefusal, RunSpec, SeedFile, StartStep};

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub use run::{ActorHome, RunActor, Stop, StopSignal};

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub use mirror::{
    Hub, Message as MirrorMessage, Mirror, MirrorConfig, TerminalGuard, mirror_socket,
    read_message as read_mirror_message, render as render_pane, view,
};
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub use pty::{Pane, PaneSize, PaneSpec, Panes};
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub use screen::{
    Color as PaneColor, Frame as PaneFrame, Run as PaneRun, Screen, Style as PaneStyle,
};

/// Watch a pane of a live run: a build or platform without the run refuses, with the
/// reason a run is refused, before anything is touched.
///
/// # Errors
/// Always, in this build.
#[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
pub async fn view(actor: &str) -> Result<(), String> {
    let _ = actor;
    Err(RunRefusal::Unsupported.statement())
}
