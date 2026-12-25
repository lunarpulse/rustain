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
mod ledger;
mod model;
mod playbook;
mod provider;
mod render;
mod room_catalog;
mod run;
mod strict;
mod validate;

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod child;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod mirror;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod pty;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod runner;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod screen;

pub use catalog::{
    Catalog, EMBEDDED_SCENES, PackError, PackIssue, PackUseError, SCENE_EXAMPLE_V1,
    SCENE_SCHEMA_V1, ScenePack, SceneSource, Selection, UnknownScene,
};
pub use ledger::{
    LIMIT, MAX_ACTIONS, Measure, Observation, Observed, Receipt, RequestCount, RunLedger,
    SceneOutcome, SceneRow, Verdict, count_requests, parse_observed, receipt,
};
pub use model::{
    ALLOWED_KEYS, AWAIT_KINDS, Actor, Await, COMMAND_KINDS, Choice, ContentBlock, INPUT_KINDS,
    Input, MAX_SCENE_ID, MAX_TIMEOUT_MS, Operand, Operation, Persona, Personas, Playbook,
    ROOM_ACTORS, ROOM_AWAIT_KINDS, ROOM_INPUT_KINDS, ROOM_KEYS, ROOM_SCENE_VERSION, ROOM_SIDES,
    RefOperand, RoomActor, RoomAwait, RoomChoice, RoomInput, RoomOperation, RoomPersonas,
    RoomScene, RoomSide, RoomStep, RoomTransfer, SCENE_VERSION, SIDES, Scene, SceneCommand, Side,
    Step, StopReason, Transfer, Turn, Usage,
};
pub use playbook::{SIZE_REFERENCE_BYTES, live_pages, replay_banner, size_line, ux_block};
pub use provider::{
    ActorScript, Bindings, CONVERSATION_TOOL, PeerBlockRef, RequestKind, Responder, Seen,
    Stop as ScriptStop, StopCause, scripts_for_room, scripts_for_scenes,
};
pub use room_catalog::{
    EMBEDDED_ROOM_SCENES, ROOM_SCENE_EXAMPLE_V2, ROOM_SCENE_SCHEMA_V2, RoomCatalog, RoomPlan,
    RoomTryError, try_room,
};
pub use run::{
    ConfigSeed, OwnedRun, ProviderEnv, RefusalSink, RunRefusal, RunSpec, SeedFile, StartStep,
};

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
pub use runner::{ReplayOptions, replay as replay_run};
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

/// How `rustain try` plays the control-centre pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TryMode {
    /// On this machine, with the pack's recorded model replies.
    Replay,
    /// By hand on two hosts with the operator's own provider: the pages, and an observer's
    /// record measured.
    Live,
}

impl TryMode {
    /// The mode a `--mode` value names.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "replay" => Some(Self::Replay),
            "live" => Some(Self::Live),
            _ => None,
        }
    }
}

/// Run `rustain try` for the control-centre pack: the exit code. Everything it says goes to
/// the two standard streams; a scene that is not in the pack, a host or build that cannot run
/// a replay, and a scene that did not hold are each said once and are a non-zero exit.
pub async fn try_pack(scene: Option<u8>, mode: TryMode) -> i32 {
    let selection = scene.map_or(Selection::Journey, Selection::Scene);
    match mode {
        TryMode::Live => live(selection),
        TryMode::Replay => {
            // Before the host is looked at or anything is made: the scene must exist.
            let planned = Catalog::embedded()
                .map_err(|error| error.to_string())
                .and_then(|catalog| {
                    catalog
                        .plan(selection)
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                });
            if let Err(error) = planned {
                eprintln!("{error}. Nothing was started.");
                return 2;
            }
            replay(selection).await
        }
    }
}

fn live(selection: Selection) -> i32 {
    use std::io::{IsTerminal as _, Read as _};
    let pages = match live_pages(selection) {
        Ok(pages) => pages,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    print!("{pages}");
    let mut input = std::io::stdin();
    if input.is_terminal() {
        return 0;
    }
    let mut record = String::new();
    if input.read_to_string(&mut record).is_err() {
        eprintln!("the observer's record could not be read.");
        return 2;
    }
    if record.trim().is_empty() {
        return 0;
    }
    match ux_block(&record) {
        Ok((block, met)) => {
            print!("\n{block}");
            i32::from(!met)
        }
        Err(why) => {
            eprintln!("the observer's record is not valid: {why}");
            2
        }
    }
}

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
async fn replay(selection: Selection) -> i32 {
    let binary = match runner::own_binary() {
        Ok(binary) => binary,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    let size = runner::binary_size(&binary);
    let options = runner::ReplayOptions {
        binary,
        selection,
        runtime_root: None,
        watch_bound: std::time::Duration::from_secs(900),
        cut: false,
    };
    match runner::replay(options).await {
        Err(sentence) => {
            eprintln!("{sentence}");
            2
        }
        Ok(ledger) => {
            // The scene lines were said as each scene ended.
            for line in ledger.summary() {
                println!("{line}");
            }
            if let Some(bytes) = size {
                println!("{}", playbook::size_line(bytes));
            }
            i32::from(!ledger.held())
        }
    }
}

#[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
async fn replay(selection: Selection) -> i32 {
    let _ = selection;
    eprintln!("{}", RunRefusal::Unsupported.statement());
    2
}
