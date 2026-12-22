//! The try-it pack's inert scene catalog (story 26.7 slice 1, ADR-26-7-01).
//!
//! Scenes are data: one v1 JSON file each under
//! `assets/try-it/control-centre/scenes/`, embedded in the executable. This module
//! loads them, validates the whole pack against the closed v1 schema and the
//! semantic rules, selects what a replay runs, and renders each scene's page.
//! It starts no process, binds no socket and reads no workspace file, and no
//! command reaches it yet: the default binary does not change behaviour. The same
//! validated [`Catalog`] is what the replay runner (slice 4) consumes, so a scene
//! is added by adding its file, never by branching on its name.

mod catalog;
mod model;
mod render;
mod strict;
mod validate;

pub use catalog::{
    Catalog, EMBEDDED_SCENES, PackError, PackIssue, PackUseError, SCENE_EXAMPLE_V1,
    SCENE_SCHEMA_V1, ScenePack, SceneSource, Selection, UnknownScene,
};
pub use model::{
    ALLOWED_KEYS, AWAIT_KINDS, Actor, Await, Choice, ContentBlock, INPUT_KINDS, Input,
    MAX_SCENE_ID, MAX_TIMEOUT_MS, Operand, Operation, Persona, Personas, Playbook, RefOperand,
    SCENE_VERSION, SIDES, Scene, Side, Step, StopReason, Transfer, Turn, Usage,
};
