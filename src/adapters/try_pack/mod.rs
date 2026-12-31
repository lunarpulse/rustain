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
//! `rustain try --room --playbook` prints the room pack's page ([`try_room`]): the live,
//! by-hand journey. `rustain try --room [--scene N]` replays the same scenes on this machine
//! ([`try_room_run`]): real rustains on real terminals, and no provider key.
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
mod room_states;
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
mod room_binding;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod room_console;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod room_player;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod runner;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
mod screen;

pub use catalog::{
    Catalog, EMBEDDED_SCENES, PackError, PackIssue, PackUseError, SCENE_EXAMPLE_V1,
    SCENE_SCHEMA_V1, ScenePack, SceneSource, Selection, UnknownScene,
};
pub use ledger::{
    Apart, LIMIT, MAX_HQ_ACTIONS, MAX_SRV_ACTIONS, Measure, Observation, Observed, Receipt,
    RequestCount, RunLedger, SceneOutcome, SceneRow, Verdict, count_requests, parse_observed,
    receipt,
};
pub use model::{
    ALLOWED_KEYS, AWAIT_KINDS, Actor, Await, COMMAND_KINDS, Choice, ContentBlock, INPUT_KINDS,
    Input, MAX_SCENE_ID, MAX_TIMEOUT_MS, Operand, Operation, Persona, Personas, Playbook,
    ROOM_ACTORS, ROOM_AWAIT_KINDS, ROOM_INPUT_KINDS, ROOM_KEYS, ROOM_SCENE_VERSION, ROOM_SIDES,
    RefOperand, RoomActor, RoomAwait, RoomChoice, RoomInput, RoomOperation, RoomPersonas,
    RoomScene, RoomSide, RoomStep, RoomTransfer, SCENE_VERSION, SIDES, Scene, SceneCommand, Side,
    Step, StopReason, Transfer, Turn, Usage,
};
pub use playbook::{
    SIZE_REFERENCE_BYTES, live_pages, replay_banner, room_replay_banner, room_window_line,
    size_line, ux_block,
};
pub use provider::{
    ActorScript, Bindings, CONVERSATION_TOOL, PeerBlockRef, RequestKind, Responder, Seen,
    Stop as ScriptStop, StopCause, scripts_for_room, scripts_for_scenes,
};
pub use room_catalog::{
    EMBEDDED_ROOM_SCENES, ROOM_SCENE_EXAMPLE_V2, ROOM_SCENE_SCHEMA_V2, RoomCatalog, RoomPlan,
    RoomTryError, try_room,
};
pub use room_states::{ALL as ROOM_STATES, RoomState, panel as room_states_panel};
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

/// Run `rustain try --room [--scene N]`: the exit code. A scene that is not in the pack, a host
/// or build that cannot run a replay, and a scene that did not hold are each said once and are
/// a non-zero exit.
pub async fn try_room_run(scene: Option<u8>) -> i32 {
    // Before the host is looked at or anything is made: the scene must exist.
    let planned = RoomCatalog::embedded()
        .map_err(|error| error.to_string())
        .and_then(|catalog| {
            catalog
                .plan(scene)
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
    if let Err(error) = planned {
        warn(&format!("{error}. Nothing was started."));
        return 2;
    }
    room_replay(scene, None).await
}

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
async fn room_replay(scene: Option<u8>, state: Option<RoomState>) -> i32 {
    use std::io::IsTerminal as _;
    if !(std::io::stdin().is_terminal()
        || std::io::stdout().is_terminal()
        || std::io::stderr().is_terminal())
    {
        warn(ROOM_NO_TERMINAL);
        return 2;
    }
    let binary = match runner::own_binary() {
        Ok(binary) => binary,
        Err(error) => {
            warn(&error);
            return 2;
        }
    };
    let size = runner::binary_size(&binary);
    let options = room_player::RoomReplayOptions {
        binary,
        scene,
        state,
        runtime_root: None,
        watch_bound: std::time::Duration::from_secs(900),
    };
    match room_player::replay_room(options).await {
        Err(sentence) => {
            warn(&sentence);
            2
        }
        Ok(ledger) => {
            // The scene lines were said as each scene ended.
            for line in ledger.summary() {
                say(&line);
            }
            say(
                "Replay run: model replies and spend are recorded. Measures are taken only in a live or by-hand run.",
            );
            if let Some(bytes) = size {
                say(&playbook::size_line(bytes));
            }
            i32::from(!ledger.held())
        }
    }
}

#[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
async fn room_replay(scene: Option<u8>, state: Option<RoomState>) -> i32 {
    let _ = (scene, state);
    warn(&RunRefusal::Unsupported.statement());
    2
}

/// Run `rustain try --room --states`: the panel, then the state its key names. The panel only
/// starts a state and judges nothing; the exit code is that of the replay.
pub async fn try_room_states() -> i32 {
    states_replay().await
}

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
async fn states_replay() -> i32 {
    use std::io::IsTerminal as _;
    if !std::io::stdin().is_terminal() {
        warn(
            "rustain try --room --states needs a terminal: it shows the four states and starts \
             the one whose key (1 to 4) you press. Nothing was started.",
        );
        return 2;
    }
    say(room_states::panel().trim_end_matches('\n'));
    match read_state_key() {
        Ok(Some(state)) => room_replay(None, Some(state)).await,
        Ok(None) => {
            say("Nothing was started.");
            0
        }
        Err(sentence) => {
            warn(sentence);
            2
        }
    }
}

#[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
async fn states_replay() -> i32 {
    warn(&RunRefusal::Unsupported.statement());
    2
}

/// The terminal modes standard input had before the chooser changed them, for the signal
/// handler that puts them back (a plain static: a handler may touch nothing else).
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
static CHOOSER_SAVED: std::sync::Mutex<Option<libc::termios>> = std::sync::Mutex::new(None);

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
extern "C" fn restore_and_die(signal: libc::c_int) {
    // SAFETY: `tcsetattr`, `signal` and `raise` are async-signal-safe; the lock is only
    // tried, never waited for, so a handler cannot deadlock against the chooser's own hold.
    unsafe {
        if let Ok(saved) = CHOOSER_SAVED.try_lock() {
            if let Some(modes) = saved.as_ref() {
                libc::tcsetattr(0, libc::TCSANOW, modes);
            }
        }
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

/// Why the chooser could not read a key.
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
const CHOOSER_FAILED: &str = "the terminal could not be set up to read a key. Nothing was started.";

/// One key from the terminal, without a line: `1` to `4` name a state; `q`, Ctrl-C, Ctrl-D or
/// a closed terminal leave. Any other key is asked again.
///
/// While it waits the terminal has no echo and no line, and Ctrl-C arrives as a key, so it
/// is a way out that restores the terminal; a signal (SIGTERM, SIGHUP, the terminal closing)
/// puts the modes back before it takes its default effect.
///
/// # Errors
/// The terminal's modes could not be read or set.
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
fn read_state_key() -> Result<Option<RoomState>, &'static str> {
    // SAFETY: plain termios and signal calls on standard input, whose modes are saved first
    // and put back on every way out that this function can see.
    unsafe {
        let mut saved: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut saved) != 0 {
            return Err(CHOOSER_FAILED);
        }
        let mut cbreak = saved;
        cbreak.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
        cbreak.c_cc[libc::VMIN] = 1;
        cbreak.c_cc[libc::VTIME] = 0;
        if let Ok(mut held) = CHOOSER_SAVED.lock() {
            *held = Some(saved);
        }
        let handler = restore_and_die as extern "C" fn(libc::c_int);
        let before: Vec<(libc::c_int, libc::sighandler_t)> =
            [libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT]
                .into_iter()
                .map(|signal| (signal, libc::signal(signal, handler as libc::sighandler_t)))
                .collect();
        let set = libc::tcsetattr(0, libc::TCSANOW, &cbreak) == 0;
        let chosen = if set {
            loop {
                let mut byte = 0_u8;
                let count = libc::read(0, (&mut byte as *mut u8).cast(), 1);
                if count <= 0 || matches!(byte, b'q' | 3 | 4) {
                    break None;
                }
                if let Some(state) = RoomState::from_key(byte) {
                    break Some(state);
                }
            }
        } else {
            None
        };
        let restored = !set || libc::tcsetattr(0, libc::TCSANOW, &saved) == 0;
        for (signal, handler) in before {
            libc::signal(signal, handler);
        }
        if let Ok(mut held) = CHOOSER_SAVED.lock() {
            *held = None;
        }
        if !set || !restored {
            return Err(CHOOSER_FAILED);
        }
        Ok(chosen)
    }
}

/// What is said when nobody could open the windows the room run waits for.
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
const ROOM_NO_TERMINAL: &str = "rustain try --room needs a terminal: it names the windows to \
    open (`rustain try --pane NAME`) and waits for them. Run it in one. To read what the scenes \
    do without running them: rustain try --room --playbook. Nothing was started.";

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
                warn(&format!("{error}. Nothing was started."));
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
            warn(&error.to_string());
            return 2;
        }
    };
    say(pages.trim_end_matches('\n'));
    let mut input = std::io::stdin();
    if input.is_terminal() {
        return 0;
    }
    let mut record = String::new();
    if input.read_to_string(&mut record).is_err() {
        warn("the observer's record could not be read.");
        return 2;
    }
    if record.trim().is_empty() {
        return 0;
    }
    match ux_block(&record) {
        Ok((block, met)) => {
            say(&format!("\n{}", block.trim_end_matches('\n')));
            i32::from(!met)
        }
        Err(why) => {
            warn(&format!("the observer's record is not valid: {why}"));
            2
        }
    }
}

/// What is said when nobody could open the windows the run waits for.
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
const NO_TERMINAL: &str = "rustain try needs a terminal: it names the windows to open \
    (`rustain try --hq`, `rustain try --srv`) and waits for them. Run it in one. Nothing was \
    started.";

#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
async fn replay(selection: Selection) -> i32 {
    use std::io::IsTerminal as _;
    if !(std::io::stdin().is_terminal()
        || std::io::stdout().is_terminal()
        || std::io::stderr().is_terminal())
    {
        warn(NO_TERMINAL);
        return 2;
    }
    let binary = match runner::own_binary() {
        Ok(binary) => binary,
        Err(error) => {
            warn(&error.to_string());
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
        deny: None,
        stall: None,
    };
    match runner::replay(options).await {
        Err(sentence) => {
            warn(&sentence);
            2
        }
        Ok(ledger) => {
            // The scene lines were said as each scene ended.
            for line in ledger.summary() {
                say(&line);
            }
            if let Some(bytes) = size {
                say(&playbook::size_line(bytes));
            }
            i32::from(!ledger.held())
        }
    }
}

#[cfg(not(all(target_os = "linux", feature = "relay-server", feature = "p2p")))]
async fn replay(selection: Selection) -> i32 {
    let _ = selection;
    warn(&RunRefusal::Unsupported.statement());
    2
}

/// Write one line to `out`; a failed write is not an error of the run.
fn write_line(out: &mut impl std::io::Write, line: &str) {
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// Say one line on standard output. A closed terminal or pipe (`rustain try | head -1`) must
/// never be a panic, which the release profile turns into an abort that leaves the run's
/// directory behind: the line is simply lost.
fn say(line: &str) {
    write_line(&mut std::io::stdout().lock(), line);
}

/// The same on standard error.
fn warn(line: &str) {
    write_line(&mut std::io::stderr().lock(), line);
}

#[cfg(test)]
mod tests {
    use super::write_line;

    /// An output that fails every write, as a closed terminal or a full disk does.
    struct Dead;

    impl std::io::Write for Dead {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn a_line_to_a_dead_output_is_lost_and_never_a_panic() {
        // `println!` would panic here; under the release profile that is an abort which
        // leaves the run's directory behind.
        write_line(&mut Dead, "scene 1 pair: held");
        let mut kept = Vec::new();
        write_line(&mut kept, "scene 1 pair: held");
        assert_eq!(kept, b"scene 1 pair: held\n");
    }
}
