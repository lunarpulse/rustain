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

mod catalog;
mod model;
mod render;
mod room_catalog;
mod run;
mod strict;
mod validate;

pub use catalog::{
    Catalog, EMBEDDED_SCENES, PackError, PackIssue, PackUseError, SCENE_EXAMPLE_V1,
    SCENE_SCHEMA_V1, ScenePack, SceneSource, Selection, UnknownScene,
};
pub use model::{
    ALLOWED_KEYS, AWAIT_KINDS, Actor, Await, Choice, ContentBlock, INPUT_KINDS, Input,
    MAX_SCENE_ID, MAX_TIMEOUT_MS, Operand, Operation, Persona, Personas, Playbook, ROOM_ACTORS,
    ROOM_AWAIT_KINDS, ROOM_INPUT_KINDS, ROOM_KEYS, ROOM_SCENE_VERSION, ROOM_SIDES, RefOperand,
    RoomActor, RoomAwait, RoomChoice, RoomInput, RoomOperation, RoomPersonas, RoomScene, RoomSide,
    RoomStep, RoomTransfer, SCENE_VERSION, SIDES, Scene, Side, Step, StopReason, Transfer, Turn,
    Usage,
};
pub use room_catalog::{
    EMBEDDED_ROOM_SCENES, ROOM_SCENE_EXAMPLE_V2, ROOM_SCENE_SCHEMA_V2, RoomCatalog, RoomPlan,
    RoomTryError, try_room,
};
pub use run::{OwnedRun, RunRefusal, RunSpec, StartStep};

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub use run::{ActorHome, RunActor, Stop, StopSignal};
