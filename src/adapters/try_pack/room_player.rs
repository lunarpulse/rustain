//! The room pack's replay (story 28.1, slice 10): the scenes of the room pack, played on
//! real rustains.
//!
//! The runtime is the merged one of `runner`: the scripted provider, [`OwnedRun`] (a closed
//! relay and one isolated rustain per actor), and a writer terminal per actor on a pseudo-terminal
//! of its own. What this adds is the room pack's own player: the actors of a plan, the pairing
//! of each of them with `dev`, a window per actor to watch, and a console.
//!
//! What the player does for an actor is what a person at that terminal does: type, press a key
//! from the closed set of [`ROOM_KEYS`](super::model::ROOM_KEYS), and decide a card through
//! the decision port, which judges it when the pane consumes it and marks it REPLAY. Nothing is
//! injected into a rustain and no configuration is written for a room: every actor starts with
//! rooms off and the scene's own steps turn them on, through the pane's own card. The only
//! file an actor starts with is its declared names (`[rooms] operator, agent, domain`), the
//! words a screen says about who spoke.
//!
//! An actor first named by a later scene (design, at scene 15) is started when that scene
//! begins, with its own window, and is paired with `dev` before the scene's first step.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use super::ledger::{RunLedger, SceneOutcome, SceneRow, count_requests};
use super::model::{
    ContentBlock, ROOM_ACTORS, RoomAwait, RoomChoice, RoomInput, RoomOperation, RoomScene,
    RoomSide, RoomStep,
};
use super::playbook;
use super::provider::{Responder, scripts_for_room};
use super::pty::{Pane, PaneSize, PaneSpec, Panes};
use super::room_binding::{Bound, Standing, judge_binding, model_turns, pairing_words_agree};
use super::room_catalog::{RoomCatalog, RoomPlan};
use super::room_console::{Console, Row, Status, paint};
use super::room_states::{self, Act, RoomState};
use super::run::{
    ConfigSeed, OwnedRun, ProviderEnv, RefusalSink, RunSpec, SeedFile, Stop, StopSignal,
    provider_environment,
};
use super::runner::{
    DECIDE_BOUND, LOOK_EVERY, OPEN_EVERY, OPEN_ROW, ROSTER, RelayLog, end_provider, link_on_screen,
    printable, relay_text, squeezed,
};
use super::say;
use crate::adapters::run_port::{Answer, Decision, Outcome};

/// The actor whose identity mints the pairing links, and that every other actor pairs with.
const DEV: &str = "dev";
/// How long a card's own text field has to open after the key that opens it.
const FIELD_BOUND: Duration = Duration::from_secs(5);
/// How long a pairing step may take.
const PAIR_BOUND_MS: u64 = 60_000;
/// The tools a room scene's model may call: none starts a process of its own.
const CHILDLESS_TOOLS: [&str; 4] = ["converse_with_peer", "Read", "Write", "Edit"];
/// The card kinds whose digest changes while the operator works in them (the limit of an invite
/// shows on the card), so a decision on one binds to the card's kind and identity.
const LIVE_CARDS: [&str; 3] = ["room_invite", "rooms_on", "room_leave"];

/// Who each actor is on a screen: operator, agent and domain as its user configuration
/// declares them.
const PEOPLE: [(&str, &str, &str); 4] = [
    ("dev", "Kira", "kira-agent"),
    ("test", "Mina", "mina-agent"),
    ("docs", "Joon", "joon-agent"),
    ("design", "Pearl", "pearl-agent"),
];

/// The key bytes of a room scene's key name, as a terminal sends them.
#[must_use]
pub fn room_key_bytes(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "enter" => b"\r",
        "esc" => b"\x1b",
        "tab" => b"\t",
        "shift_tab" => b"\x1b[Z",
        "up" => b"\x1b[A",
        "down" => b"\x1b[B",
        "right" => b"\x1b[C",
        "left" => b"\x1b[D",
        "page_up" => b"\x1b[5~",
        "page_down" => b"\x1b[6~",
        "home" => b"\x1b[H",
        "end" => b"\x1b[F",
        "space" => b" ",
        "ctrl_x_enter" => b"\x18\r",
        "ctrl_x_j" => b"\x18j",
        "ctrl_x_o" => b"\x18o",
        "rooms_turn_on" => b"t",
        "room_new" => b"n",
        "room_members" => b"m",
        "room_say" => b"r",
        "member_invite" => b"i",
        "member_coop" => b"o",
        "room_actions" => b"a",
        "room_leave" => b"L",
        "invite_limit" => b"l",
        "share_summary" => b"u",
        _ => return None,
    })
}

/// The answer a scene's choice stands for on a card.
#[must_use]
pub const fn room_answer(choice: RoomChoice) -> Answer {
    match choice {
        RoomChoice::Confirm | RoomChoice::AllowOnce | RoomChoice::Accept | RoomChoice::TurnOn => {
            Answer::Yes
        }
        RoomChoice::Deny | RoomChoice::Decline | RoomChoice::KeepOff => Answer::No,
    }
}

/// What `actor`'s configuration directory starts with: its declared names, and nothing about
/// whether rooms are on.
fn user_files(actor: &str) -> Vec<(PathBuf, String)> {
    let Some((_, operator, agent)) = PEOPLE.iter().find(|(name, _, _)| *name == actor) else {
        return Vec::new();
    };
    vec![(
        PathBuf::from("config.toml"),
        format!("[rooms]\noperator = \"{operator}\"\nagent = \"{agent}\"\ndomain = \"{actor}\"\n"),
    )]
}

fn roster_seed(actor: &str) -> SeedFile {
    SeedFile {
        actor: actor.to_owned(),
        path: PathBuf::from(".rustain/p2p.json"),
        contents: ROSTER.to_owned(),
    }
}

/// A plan this player cannot perform is refused before anything starts, saying why.
fn refuse_unplayable(plan: &RoomPlan<'_>) -> Result<(), String> {
    for scene in plan.scenes() {
        for step in &scene.steps {
            let kind = match &step.operation {
                RoomOperation::Transfer(_) => Some("a transfer"),
                RoomOperation::Await(
                    RoomAwait::PairLink { .. }
                    | RoomAwait::Ask { .. }
                    | RoomAwait::Fact { .. }
                    | RoomAwait::Answered { .. },
                ) => Some("a wait for a link, an ask, a fact or an answer"),
                RoomOperation::Input(RoomInput::Key { value })
                    if room_key_bytes(value).is_none() =>
                {
                    Some("a key it does not know")
                }
                _ => None,
            };
            if let Some(kind) = kind {
                return Err(format!(
                    "scene {} has {kind}, which the room replay does not play. Nothing was \
                     started.",
                    scene.id
                ));
            }
        }
        for (_, persona) in scene.personas.present() {
            for turn in &persona.turns {
                for block in &turn.content {
                    if let ContentBlock::ToolUse { name, .. } = block {
                        if !CHILDLESS_TOOLS.contains(&name.as_str()) {
                            return Err(format!(
                                "scene {} calls the tool {}, which may start a child the \
                                 run's teardown does not reach. Nothing was started.",
                                scene.id,
                                printable(name)
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// The actors a scene names, in the order the pack starts them.
fn actors_of(scene: &RoomScene) -> Vec<&'static str> {
    ROOM_ACTORS
        .into_iter()
        .filter(|name| scene.steps.iter().any(|step| step.side.as_str() == *name))
        .collect()
}

/// What a room replay is asked to do.
#[derive(Debug, Clone)]
pub struct RoomReplayOptions {
    /// The rustain executable every actor runs.
    pub binary: PathBuf,
    /// The scene to play with the scenes it needs first; `None` is the whole pack.
    pub scene: Option<u8>,
    /// Play one of the four states of story 28.8 instead: scene 9, then the state.
    pub state: Option<RoomState>,
    /// Where the run's directory is made; `None` is the host's runtime directory.
    pub runtime_root: Option<PathBuf>,
    /// How long the run waits for each window to be open.
    pub watch_bound: Duration,
}

/// Why a step did not happen.
#[derive(Debug)]
enum Fail {
    Step(String),
    Stopped(String),
}

type Done = Result<(), Fail>;

/// Play the room pack. `Err` is a refusal before anything was started; `Ok` is what happened,
/// which holds only if the ledger does.
///
/// Must be awaited on the process's main thread, like every run.
///
/// # Errors
/// The scene is not in the pack, the plan cannot be played, or the run could not start.
pub async fn replay_room(options: RoomReplayOptions) -> Result<RunLedger, String> {
    let catalog =
        RoomCatalog::embedded().map_err(|error| format!("{error}. Nothing was started."))?;
    let plan = catalog
        .plan(options.state.map_or(options.scene, |_| Some(9)))
        .map_err(|error| format!("{error}. Nothing was started."))?;
    refuse_unplayable(&plan)?;
    if !crate::adapters::run_port::descriptor_free() {
        return Err(crate::adapters::run_port::DESCRIPTOR_BUSY.to_owned());
    }
    // A viewer that is gone must be an error on its socket and never the end of the run.
    // SAFETY: `signal` with `SIG_IGN` only sets a disposition.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let responder = Responder::start("room", scripts_for_room(&plan))
        .await
        .map_err(|error| {
            format!("the scripted provider could not start: {error}. Nothing was started.")
        })?;
    let mut provider = Vec::new();
    for actor in ROOM_ACTORS {
        let (Some(base_url), Some(key)) = (responder.base_url(actor), responder.key(actor)) else {
            responder.shutdown().await;
            return Err(
                "the scripted provider has no listener for an actor. Nothing was started.".into(),
            );
        };
        provider.push(ProviderEnv {
            actor: actor.to_owned(),
            base_url,
            key: key.to_owned(),
        });
    }

    // The first scene's actors start with the run; dev always does, it mints the links.
    let first = plan
        .scenes()
        .first()
        .map(|scene| actors_of(scene))
        .unwrap_or_default();
    let initial: Vec<&str> = ROOM_ACTORS
        .into_iter()
        .filter(|name| *name == DEV || first.contains(name))
        .collect();

    let relay_lines = Arc::new(Mutex::new(RelayLog::default()));
    let mut spec = RunSpec::new(options.binary.clone(), &initial, DEV);
    spec.runtime_root = options.runtime_root.clone();
    let sink = Arc::clone(&relay_lines);
    spec.refusals = Some(RefusalSink::new(move |line| {
        sink.lock().push(printable(line));
    }));
    spec.seed = initial.iter().map(|actor| roster_seed(actor)).collect();
    spec.provider = provider;
    spec.config = Some(ConfigSeed::new(|actor, _ids| user_files(actor)));

    let mut run = match OwnedRun::start(spec).await {
        Ok(run) => run,
        Err(refusal) => {
            responder.shutdown().await;
            return Err(refusal.statement());
        }
    };
    let mut panes = match Panes::open(run.run_dir()) {
        Ok(panes) => panes,
        Err(error) => {
            responder.shutdown().await;
            run.shutdown();
            return Err(format!("the panes could not be made: {error}"));
        }
    };
    let console = match Console::open(run.run_dir()) {
        Ok(console) => console,
        Err(error) => {
            drop(panes);
            responder.shutdown().await;
            run.shutdown();
            return Err(format!("the console could not be made: {error}"));
        }
    };

    let mut ledger = RunLedger::default();
    let outcome = {
        let mut player = RoomPlayer {
            run: &mut run,
            panes: &mut panes,
            responder: &responder,
            console: &console,
            title: if options.state.is_some() {
                "rustain try --room --states"
            } else {
                "rustain try --room"
            },
            painted_relay: std::cell::Cell::new(0),
            rows: console_rows(&plan, options.state),
            relay: relay_lines,
            relay_mark: 0,
            binary: options.binary.clone(),
            started: Vec::new(),
            pairs: 0,
            decisions: BTreeMap::new(),
            invites: BTreeMap::new(),
            writers: BTreeMap::new(),
            last_open: BTreeMap::new(),
            ledger: &mut ledger,
        };
        player.play(&plan, &options).await
    };
    ledger.requests(count_requests(&responder.seen()));
    if let Err(reason) = outcome {
        ledger.ended(&reason);
    }
    // The console and panes first, then the provider, then the run: the order each was made
    // in, reversed.
    drop(console);
    drop(panes);
    responder.shutdown().await;
    run.shutdown();
    Ok(ledger)
}

/// The console's rows for a plan: every scene waiting, with who to watch.
fn console_rows(plan: &RoomPlan<'_>, state: Option<RoomState>) -> Vec<Row> {
    let first = plan
        .scenes()
        .first()
        .map(|scene| actors_of(scene))
        .unwrap_or_default();
    let state_row = state.map(|state| Row {
        id: state.scene_id(),
        name: state.slug().to_owned(),
        status: Status::Waiting,
        watch: state.watch().to_owned(),
        now: state.proves().to_owned(),
        look: state.look().to_owned(),
    });
    let rows = plan
        .scenes()
        .iter()
        .map(|scene| {
            let named = actors_of(scene);
            let late: Vec<&str> = named
                .iter()
                .copied()
                .filter(|name| !first.contains(name) && *name != DEV)
                .collect();
            let watch = if late.is_empty() {
                named.join(", ")
            } else {
                let rest: Vec<&str> = named
                    .iter()
                    .copied()
                    .filter(|n| !late.contains(n))
                    .collect();
                format!("window 2: {}, {}", late.join(", "), rest.join(", "))
            };
            Row {
                id: scene.id,
                name: scene.scene.clone(),
                status: Status::Waiting,
                watch,
                now: scene.playbook.instruction.clone(),
                look: scene.playbook.expect.clone(),
            }
        })
        .collect::<Vec<Row>>();
    rows.into_iter().chain(state_row).collect()
}

/// How a scene ended, for the loop.
enum Settled {
    Held,
    NotHeld,
    Ended(String),
}

/// Everything a room replay holds while it plays.
struct RoomPlayer<'a> {
    run: &'a mut OwnedRun,
    panes: &'a mut Panes,
    responder: &'a Responder,
    console: &'a Console,
    title: &'static str,
    /// Where the relay's log stood when the console was last painted.
    painted_relay: std::cell::Cell<usize>,
    rows: Vec<Row>,
    relay: Arc<Mutex<RelayLog>>,
    relay_mark: usize,
    binary: PathBuf,
    /// The actors with a writer terminal, in the order they started.
    started: Vec<String>,
    /// How many pairings were made: each pairing's `rustain pair` terminal has its own name.
    pairs: usize,
    decisions: BTreeMap<String, Bound>,
    /// The invite each writer was shown, by identity: a later sight must be the same one.
    /// Spent when the invite is answered.
    invites: BTreeMap<String, String>,
    /// The writer (incarnation and lease) each pane's first card was seen on: a card seen again
    /// must be on that writer.
    writers: BTreeMap<String, (String, u64)>,
    last_open: BTreeMap<String, Instant>,
    ledger: &'a mut RunLedger,
}

impl RoomPlayer<'_> {
    async fn play(
        &mut self,
        plan: &RoomPlan<'_>,
        options: &RoomReplayOptions,
    ) -> Result<(), String> {
        self.repaint();
        let first = plan
            .scenes()
            .first()
            .map(|scene| actors_of(scene))
            .unwrap_or_default();
        let initial: Vec<&str> = ROOM_ACTORS
            .into_iter()
            .filter(|name| *name == DEV || first.contains(name))
            .collect();
        for actor in &initial {
            self.start_writer(actor)?;
        }
        say(&playbook::room_replay_banner(&initial));
        self.wait_for_windows(&initial, options.watch_bound).await?;
        for actor in initial.iter().filter(|actor| **actor != DEV) {
            self.pair_with_dev(actor).await.map_err(Self::reason)?;
        }
        for (index, scene) in plan.scenes().iter().enumerate() {
            self.rows[index].status = Status::Playing;
            self.repaint();
            let mut done = 0;
            let result = self.scene(scene, options, &mut done).await;
            let row = (scene.id, scene.scene.clone(), scene.playbook.proves.clone());
            match self.settle(index, row, result, done, scene.steps.len()) {
                Settled::Held => {}
                Settled::NotHeld => return Ok(()),
                Settled::Ended(reason) => return Err(reason),
            }
        }
        if let Some(state) = options.state {
            let index = plan.scenes().len();
            self.rows[index].status = Status::Playing;
            self.repaint();
            let acts = room_states::acts(state);
            let mut done = 0;
            let result = self.acts(&acts, &mut done).await;
            let row = (
                state.scene_id(),
                state.slug().to_owned(),
                state.proves().to_owned(),
            );
            if let Settled::Ended(reason) = self.settle(index, row, result, done, acts.len()) {
                return Err(reason);
            }
        }
        Ok(())
    }

    /// Say how a scene (or a state) ended, on the console, in the ledger and on standard
    /// output; a scene that did not hold ends the provider.
    fn settle(
        &mut self,
        index: usize,
        (id, name, proves): (u8, String, String),
        result: Done,
        done: usize,
        total: usize,
    ) -> Settled {
        self.decisions.clear();
        self.invites.clear();
        self.writers.clear();
        // These journeys ask no model: a scene that held but asked one did not hold what it
        // claims (nothing reaches an agent from a room that nobody named it in).
        let result = match result {
            Ok(()) if model_turns(&self.responder.seen()) > 0 => Err(Fail::Step(
                "after the last step: a model was asked for a turn; these scenes ask none"
                    .to_owned(),
            )),
            other => other,
        };
        let (outcome, ended) = match result {
            Ok(()) => (SceneOutcome::Held, None),
            Err(Fail::Step(reason)) => (
                SceneOutcome::DidNotHold(if done >= total {
                    format!("All {total} steps ran, then: {reason}")
                } else {
                    format!("Step {} of {total}: {reason}", done + 1)
                }),
                None,
            ),
            Err(Fail::Stopped(reason)) => (
                SceneOutcome::DidNotHold(format!(
                    "Step {} of {total}: the run ended: {reason}",
                    done + 1
                )),
                Some(reason),
            ),
        };
        self.rows[index].status = if outcome == SceneOutcome::Held {
            Status::Matched
        } else {
            Status::Differs
        };
        self.repaint();
        let row = SceneRow {
            id,
            name,
            proves,
            outcome: outcome.clone(),
            steps: done,
        };
        say(&row.line());
        if let SceneOutcome::DidNotHold(reason) = &outcome {
            end_provider(self.responder, reason);
        }
        self.ledger.scene(row);
        match (ended, outcome) {
            (Some(reason), _) => Settled::Ended(reason),
            (None, SceneOutcome::Held) => Settled::Held,
            (None, SceneOutcome::DidNotHold(_)) => Settled::NotHeld,
        }
    }

    /// Perform the acts of a state, in order.
    async fn acts(&mut self, acts: &[Act], done: &mut usize) -> Done {
        for act in acts {
            self.act(act).await?;
            *done += 1;
            self.repaint();
        }
        Ok(())
    }

    async fn act(&mut self, act: &Act) -> Done {
        match *act {
            Act::Key(actor, key) => {
                let bytes = room_key_bytes(key)
                    .ok_or_else(|| Fail::Step("a key the room replay does not know".into()))?;
                self.wait_for_a_room_card_to_take_keys(actor).await?;
                self.type_into(actor, bytes)
            }
            Act::Sees(actor, text, ms) => {
                let wanted = squeezed(text);
                let side = Self::side_of(actor)?;
                self.until(&format!("`{text}` on {actor}"), ms, |me| {
                    me.side_text(side).contains(&wanted).then_some(())
                })
                .await
            }
            Act::Lacks(actor, text) => {
                let side = Self::side_of(actor)?;
                if self.side_text(side).contains(&squeezed(text)) {
                    return Err(Fail::Step(format!(
                        "`{text}` is on {actor}, and must not be"
                    )));
                }
                Ok(())
            }
            Act::Fresh(actor, text, ms, members) => self.fresh(actor, text, ms, members).await,
            Act::Card(actor, kind) => {
                let found = self.await_card(actor, kind, 10_000).await?;
                self.decisions.insert(actor.to_owned(), found);
                Ok(())
            }
            Act::Decide(actor, choice) => self.decide(actor, choice).await,
            Act::Stop(actor) => self
                .run
                .stop_actor(actor)
                .map_err(|refusal| Fail::Step(refusal.statement())),
        }
    }

    fn side_of(actor: &str) -> Result<RoomSide, Fail> {
        match actor {
            "dev" => Ok(RoomSide::Dev),
            "test" => Ok(RoomSide::Test),
            "docs" => Ok(RoomSide::Docs),
            "design" => Ok(RoomSide::Design),
            _ => Err(Fail::Step(format!(
                "{actor} is not an actor of the room pack"
            ))),
        }
    }

    /// Wait `ms` milliseconds, looking at the run's own end every beat.
    async fn pause(&mut self, ms: u64) -> Done {
        let until = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < until {
            if let Some(reason) = self.stop_reason().await {
                return Err(Fail::Stopped(reason));
            }
        }
        Ok(())
    }

    /// A band that is not pushed is read from a fresh door, as a person reads it: close the
    /// door, open it, and look, again and again until `text` is there or `ms` has passed.
    async fn fresh(&mut self, actor: &str, text: &str, ms: u64, members: bool) -> Done {
        let wanted = squeezed(text);
        let side = Self::side_of(actor)?;
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            self.type_into(actor, b"\x1b")?;
            self.pause(600).await?;
            self.type_into(actor, b"\x18o")?;
            self.pause(1_200).await?;
            if members && !self.side_text(side).contains("MEMBERS") {
                self.type_into(actor, b"m")?;
                self.pause(500).await?;
            }
            if self.side_text(side).contains(&wanted) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Fail::Step(format!(
                    "`{text}` on {actor} did not happen within {ms} ms"
                )));
            }
            self.pause(1_500).await?;
        }
    }

    fn reason(fail: Fail) -> String {
        match fail {
            Fail::Step(reason) | Fail::Stopped(reason) => reason,
        }
    }

    fn repaint(&self) {
        let relay = self.relay.lock();
        self.painted_relay.set(relay.mark());
        let lines: Vec<String> = relay.since(0).cloned().collect();
        drop(relay);
        self.console.show(&paint(self.title, &self.rows, &lines));
    }

    /// One scene: start and pair the actors it names that are not up yet, then its steps.
    async fn scene(
        &mut self,
        scene: &RoomScene,
        options: &RoomReplayOptions,
        done: &mut usize,
    ) -> Done {
        self.relay_mark = self.relay.lock().mark();
        let late: Vec<&str> = actors_of(scene)
            .into_iter()
            .filter(|name| !self.started.iter().any(|started| started == name))
            .collect();
        for actor in &late {
            self.run
                .add_actor(actor, &[roster_seed(actor)], &user_files(actor))
                .await
                .map_err(|refusal| Fail::Step(refusal.statement()))?;
            self.start_writer(actor).map_err(Fail::Step)?;
        }
        if !late.is_empty() {
            say(&playbook::room_window_line(&late));
            self.wait_for_windows(&late, options.watch_bound)
                .await
                .map_err(Fail::Stopped)?;
            for actor in &late {
                self.pair_with_dev(actor).await?;
            }
        }
        for step in &scene.steps {
            self.step(step).await?;
            *done += 1;
            self.repaint();
        }
        Ok(())
    }

    fn start_writer(&mut self, actor: &str) -> Result<(), String> {
        let env = provider_environment(self.run_provider(actor).as_ref());
        self.spawn_pane(actor, None, &["daemon", "attach"], &env)?;
        self.started.push(actor.to_owned());
        Ok(())
    }

    fn run_provider(&self, actor: &str) -> Option<ProviderEnv> {
        let (base_url, key) = (self.responder.base_url(actor)?, self.responder.key(actor)?);
        Some(ProviderEnv {
            actor: actor.to_owned(),
            base_url,
            key: key.to_owned(),
        })
    }

    fn spawn_pane(
        &mut self,
        actor: &str,
        name: Option<&str>,
        args: &[&str],
        env: &[(&'static str, String)],
    ) -> Result<(), String> {
        let home = self
            .run
            .actor(actor)
            .ok_or_else(|| format!("{actor} is not part of this run"))?
            .home()
            .clone();
        let extra: Vec<(&str, &str)> = env
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let spec = PaneSpec {
            binary: &self.binary,
            join_dir: self.run.join_dir(),
            ca_path: self.run.ca_path(),
            args,
            size: PaneSize::TUI,
            name,
            extra_env: &extra,
        };
        self.panes
            .spawn(&home, &spec)
            .map(|_| ())
            .map_err(|error| format!("the {actor} terminal could not be started: {error}"))
    }

    /// Wait until each of these windows has been opened at least once.
    async fn wait_for_windows(&mut self, actors: &[&str], bound: Duration) -> Result<(), String> {
        let deadline = Instant::now() + bound;
        let mut opened: Vec<&str> = Vec::new();
        loop {
            for name in actors {
                let watched = self.panes.get(name).is_some_and(|pane| pane.viewers() > 0);
                if watched && !opened.contains(name) {
                    opened.push(name);
                }
            }
            if opened.len() == actors.len() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("not every window was opened in time".to_owned());
            }
            if let Some(reason) = self.stop_reason().await {
                return Err(reason);
            }
        }
    }

    /// Whether the run should end now, looking for at most one beat.
    async fn stop_reason(&mut self) -> Option<String> {
        // A line the relay reports while a step waits is on the console now, not at the next
        // step.
        if self.relay.lock().mark() != self.painted_relay.get() {
            self.repaint();
        }
        if let Some(stop) = self.responder.stopped() {
            return Some(format!("the scripted provider stopped: {stop}"));
        }
        match tokio::time::timeout(LOOK_EVERY, self.run.wait_for_stop()).await {
            Ok(Stop::Signal(signal)) => Some(match signal {
                StopSignal::Interrupt => "interrupted (Ctrl-C)".to_owned(),
                StopSignal::Terminate => "terminated".to_owned(),
                StopSignal::Hangup => "the terminal went away".to_owned(),
                StopSignal::Quit => "quit".to_owned(),
            }),
            Ok(Stop::ActorExited { actor, status }) => Some(format!(
                "the rustain of {actor} ended on its own ({status})"
            )),
            Err(_) => None,
        }
    }

    /// Wait until `probe` finds something, within `timeout_ms`.
    async fn until<T>(
        &mut self,
        what: &str,
        timeout_ms: u64,
        mut probe: impl FnMut(&mut Self) -> Option<T>,
    ) -> Result<T, Fail> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if let Some(found) = probe(self) {
                return Ok(found);
            }
            if Instant::now() >= deadline {
                return Err(Fail::Step(format!(
                    "{what} did not happen within {timeout_ms} ms"
                )));
            }
            if let Some(reason) = self.stop_reason().await {
                return Err(Fail::Stopped(reason));
            }
        }
    }

    // ─── pairing ────────────────────────────────────────────────────────────

    /// The shipped ceremony between `dev` and `actor`: `dev`'s `rustain pair` mints a link, it is
    /// pasted into the actor's writer, both read the words and each confirms.
    async fn pair_with_dev(&mut self, actor: &str) -> Done {
        self.pairs += 1;
        let name = format!("pair{}", self.pairs);
        let env = provider_environment(self.run_provider(DEV).as_ref());
        self.spawn_pane(DEV, Some(&name), &["pair"], &env)
            .map_err(Fail::Step)?;
        let cols = usize::from(PaneSize::TUI.cols);
        let link = {
            let pane = name.clone();
            self.until("the pairing link", PAIR_BOUND_MS, move |me| {
                link_on_screen(&me.panes.get(&pane)?.screen_text(), cols)
            })
            .await?
        };
        self.type_into(actor, format!("\x1b[200~{link}\x1b[201~").as_bytes())?;
        let theirs = self.await_card(actor, "pair", PAIR_BOUND_MS).await?;
        let ours = self.await_card(&name, "pair", PAIR_BOUND_MS).await?;
        pairing_words_agree(&theirs.decision, &ours.decision).map_err(Fail::Step)?;
        self.decisions.insert("pair_theirs".to_owned(), theirs);
        self.decisions.insert("pair_ours".to_owned(), ours);
        self.decide("pair_theirs", RoomChoice::Confirm).await?;
        self.decide("pair_ours", RoomChoice::Confirm).await?;
        self.decisions.clear();
        let writer = actor.to_owned();
        self.until(
            &format!("{actor}'s pairing receipt"),
            PAIR_BOUND_MS,
            move |me| {
                squeezed(&me.panes.get(&writer)?.screen_text())
                    .contains("Paired with")
                    .then_some(())
            },
        )
        .await?;
        self.until("dev's pairing receipt", PAIR_BOUND_MS, move |me| {
            squeezed(&me.panes.get(&name)?.screen_text())
                .contains("round trip")
                .then_some(())
        })
        .await
    }

    // ─── steps ──────────────────────────────────────────────────────────────

    async fn step(&mut self, step: &RoomStep) -> Done {
        match &step.operation {
            RoomOperation::Await(await_) => self.wait_for(step.side, await_).await,
            RoomOperation::Input(input) => self.input(step.side, input).await,
            RoomOperation::Transfer(_) => Err(Fail::Step(
                "a transfer is not played by the room replay".to_owned(),
            )),
        }
    }

    /// The text a side shows: its terminal's screen, or the relay's lines of this scene.
    fn side_text(&self, side: RoomSide) -> String {
        match side.actor() {
            Some(actor) => squeezed(
                &self
                    .panes
                    .get(actor.as_str())
                    .map(Pane::screen_text)
                    .unwrap_or_default(),
            ),
            None => {
                let names: Vec<String> = ROOM_ACTORS
                    .into_iter()
                    .filter_map(|actor| self.run.endpoint_id(actor))
                    .filter_map(super::runner::peer_id)
                    .collect();
                squeezed(&relay_text(&self.relay.lock(), self.relay_mark, &names))
            }
        }
    }

    fn writer_pane(side: RoomSide) -> Result<String, Fail> {
        side.actor()
            .map(|actor| actor.as_str().to_owned())
            .ok_or_else(|| Fail::Step(format!("{} has no terminal", side.as_str())))
    }

    async fn wait_for(&mut self, side: RoomSide, await_: &RoomAwait) -> Done {
        let bound = await_.timeout_ms();
        let (binding, kind) = match await_ {
            RoomAwait::Visible { text, .. } => {
                let wanted = squeezed(text);
                let seen = self
                    .until(&format!("`{text}` on {}", side.as_str()), bound, |me| {
                        me.side_text(side).contains(&wanted).then_some(())
                    })
                    .await;
                return match seen {
                    Err(Fail::Step(reason)) => {
                        let screen: Vec<char> = self
                            .side_text(side)
                            .chars()
                            .filter(char::is_ascii)
                            .collect();
                        let tail: String =
                            screen[screen.len().saturating_sub(900)..].iter().collect();
                        Err(Fail::Step(format!(
                            "{reason}; the screen ended with: {}",
                            squeezed(&tail)
                        )))
                    }
                    other => other,
                };
            }
            RoomAwait::PairDecision { binding, .. } => (binding, "pair"),
            RoomAwait::PermissionDecision { binding, .. } => (binding, "permission"),
            RoomAwait::RoomInviteDecision { binding, .. } => (binding, "room_invite"),
            RoomAwait::RoomsSwitchDecision { binding, .. } => (binding, "rooms_on"),
            // Refused before the run starts.
            _ => {
                return Err(Fail::Step(
                    "a wait the room replay does not play".to_owned(),
                ));
            }
        };
        let pane = Self::writer_pane(side)?;
        let found = self.await_card(&pane, kind, bound).await?;
        self.decisions.insert(binding.clone(), found);
        Ok(())
    }

    /// Wait for the pane's port to show a card of `kind`. A card that waits in the queue is
    /// opened as a person opens it, by the keys the product's own footer names.
    async fn await_card(&mut self, pane: &str, kind: &str, timeout_ms: u64) -> Result<Bound, Fail> {
        let bound = self.observe_card(pane, kind, timeout_ms).await?;
        let writer = (bound.incarnation.clone(), bound.lease);
        match self.writers.get(pane) {
            Some(first) if *first != writer => Err(Fail::Step(format!(
                "{pane} is not the writer its first card was seen on"
            ))),
            _ => {
                self.writers.insert(pane.to_owned(), writer);
                Ok(bound)
            }
        }
    }

    async fn observe_card(
        &mut self,
        pane: &str,
        kind: &str,
        timeout_ms: u64,
    ) -> Result<Bound, Fail> {
        let pane = pane.to_owned();
        let kind = kind.to_owned();
        self.until(&format!("a {kind} card on {pane}"), timeout_ms, |me| {
            let client = me.panes.get(&pane)?.port()?.clone();
            let state = client.current().ok()?;
            let Some(card) = state.decision.clone() else {
                if state.queued > 0 {
                    me.open_queue(&pane);
                }
                return None;
            };
            // A room's card counts once it is in front and its 500 ms have passed (`armed`):
            // the queue may be showing its list, which a person opens first.
            let ready = card.kind == kind
                && !card.answers.is_empty()
                && (card.armed || !LIVE_CARDS.contains(&kind.as_str()));
            if !ready {
                if card.kind == kind {
                    me.open_queue(&pane);
                }
                return None;
            }
            let bound = Bound::observe(&pane, &state)?;
            // A second sight of an invite the scene already observed is the same invite (its
            // limit was set meanwhile), never another one.
            if kind == "room_invite" {
                match me.invites.get(&pane) {
                    Some(first) if *first != bound.decision.id => return None,
                    _ => {
                        me.invites.insert(pane.clone(), bound.decision.id.clone());
                    }
                }
            }
            Some(bound)
        })
        .await
    }

    /// One key to open the queue or its first row, at most every 700 ms.
    fn open_queue(&mut self, pane: &str) {
        let now = Instant::now();
        if self
            .last_open
            .get(pane)
            .is_some_and(|at| now.duration_since(*at) < OPEN_EVERY)
        {
            return;
        }
        let Some(target) = self.panes.get(pane) else {
            return;
        };
        let screen = target.screen_text();
        let keys: &[u8] = if screen.contains(OPEN_ROW) {
            b"\r"
        } else if !screen.contains("Decision:") && screen.contains("Needs you (") {
            b"\x18q"
        } else {
            return;
        };
        if target.send_input(keys).is_ok() {
            self.last_open.insert(pane.to_owned(), now);
            self.ledger.stimulus();
        }
    }

    fn type_into(&self, actor: &str, bytes: &[u8]) -> Done {
        let pane = self
            .panes
            .get(actor)
            .ok_or_else(|| Fail::Step(format!("{actor} has no terminal")))?;
        pane.send_input(bytes).map_err(|error| {
            Fail::Step(format!(
                "{actor}'s terminal did not take the input: {error}"
            ))
        })
    }

    /// Typed text is never an answer: letters reach a card in front as its keys. Text goes in
    /// only while no card is in front, or while the card's own text field is open (an invite's
    /// limit, which the key before it opens: a person waits for the field to show, and so does
    /// the replay, within [`FIELD_BOUND`]); a `decide` step, which the port judges, is the only
    /// way to answer a card.
    async fn wait_for_text_to_be_allowed(&mut self, pane: &str) -> Done {
        let Some(client) = self.panes.get(pane).and_then(|pane| pane.port()).cloned() else {
            return Ok(());
        };
        let deadline = Instant::now() + FIELD_BOUND;
        loop {
            let state = client
                .current()
                .map_err(|error| Fail::Step(format!("{pane} did not answer: {error}")))?;
            match state.decision {
                // The card's own field is open, and the card is the invite this writer was
                // shown: the text goes to that field.
                Some(card) if card.typing => {
                    return match self.invites.get(pane) {
                        Some(seen) if *seen != card.id => Err(Fail::Step(format!(
                            "the field open on {pane} is not the invite that was awaited"
                        ))),
                        _ => Ok(()),
                    };
                }
                Some(card) => {
                    if Instant::now() >= deadline {
                        return Err(Fail::Step(format!(
                            "text was typed into {pane} over a {} card",
                            card.kind
                        )));
                    }
                    if let Some(reason) = self.stop_reason().await {
                        return Err(Fail::Stopped(reason));
                    }
                }
                None => return Ok(()),
            }
        }
    }

    /// A room's card takes no key in its first 500 ms: a person's key before then is dropped,
    /// so a person waits. So does the replay, within [`FIELD_BOUND`]; a card that still takes
    /// none then fails the step, and no key is sent.
    async fn wait_for_a_room_card_to_take_keys(&mut self, pane: &str) -> Done {
        let Some(client) = self.panes.get(pane).and_then(|pane| pane.port()).cloned() else {
            return Ok(());
        };
        let deadline = Instant::now() + FIELD_BOUND;
        loop {
            let state = client
                .current()
                .map_err(|error| Fail::Step(format!("{pane} did not answer: {error}")))?;
            match state.decision {
                Some(card)
                    if LIVE_CARDS.contains(&card.kind.as_str()) && !card.armed && !card.typing =>
                {
                    if Instant::now() >= deadline {
                        return Err(Fail::Step(format!(
                            "the {} card on {pane} never took keys",
                            card.kind
                        )));
                    }
                    if let Some(reason) = self.stop_reason().await {
                        return Err(Fail::Stopped(reason));
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    async fn input(&mut self, side: RoomSide, input: &RoomInput) -> Done {
        let pane = Self::writer_pane(side)?;
        match input {
            RoomInput::Text { value } => {
                let text = match value {
                    super::model::Operand::Literal(text) => text.clone(),
                    super::model::Operand::Ref(_) => {
                        return Err(Fail::Step("the room replay binds no fact to type".into()));
                    }
                };
                self.wait_for_text_to_be_allowed(&pane).await?;
                self.type_into(&pane, text.as_bytes())
            }
            RoomInput::Key { value } => {
                let bytes = room_key_bytes(value)
                    .ok_or_else(|| Fail::Step("a key the room replay does not know".into()))?;
                self.wait_for_a_room_card_to_take_keys(&pane).await?;
                self.type_into(&pane, bytes)
            }
            RoomInput::Decide { reference, choice } => self.decide(reference, *choice).await,
        }
    }

    /// Decide the card the scene awaited. The pane judges it once, when it consumes it; a
    /// refusal for being too early is tried again within a bound, any other refusal is final.
    ///
    /// A pairing or permission card is answered exactly as it was shown. A room's card changes
    /// under the operator's hands (the limit appears on the invite as it is set), so its
    /// decision binds, at the moment it is made, to the card in front: its kind and its
    /// identity must be the ones awaited, and the port still judges the lease, the writer's
    /// incarnation, the card's digest as it is now, the 500 ms guard and the answers the card
    /// offers (an invite offers an accept only once the limit is set).
    async fn decide(&mut self, reference: &str, choice: RoomChoice) -> Done {
        let bound = self
            .decisions
            .get(reference)
            .cloned()
            .ok_or_else(|| Fail::Step("the decision to answer was never awaited".into()))?;
        let answer = room_answer(choice);
        let deadline = Instant::now() + DECIDE_BOUND;
        loop {
            let client = self
                .panes
                .get(&bound.pane)
                .and_then(|pane| pane.port())
                .cloned()
                .ok_or_else(|| Fail::Step(format!("{} has no decision port", bound.pane)))?;
            let state = client
                .current()
                .map_err(|error| Fail::Step(format!("{} did not answer: {error}", bound.pane)))?;
            let card = match judge_binding(&bound, &state) {
                Standing::Same(card) => card,
                Standing::Changed(why) => return Err(Fail::Step(why)),
                Standing::Absent if Instant::now() < deadline => {
                    if let Some(reason) = self.stop_reason().await {
                        return Err(Fail::Stopped(reason));
                    }
                    continue;
                }
                Standing::Absent => {
                    return Err(Fail::Step(format!(
                        "the card awaited on {} is gone",
                        bound.pane
                    )));
                }
            };
            let outcome = client
                .decide(&state, &card, answer)
                .map_err(|error| Fail::Step(format!("{} did not answer: {error}", bound.pane)))?;
            match outcome {
                Outcome::Applied => {
                    if bound.decision.kind == "room_invite" {
                        // The edit this binding allowed is spent; a later invite is a new one.
                        self.invites.remove(&bound.pane);
                    }
                    return Ok(());
                }
                // Too early, or not yet offered (an invite offers an accept only once its limit
                // is set): looked at again within the bound.
                Outcome::Unarmed | Outcome::NotOffered if Instant::now() < deadline => {
                    if let Some(reason) = self.stop_reason().await {
                        return Err(Fail::Stopped(reason));
                    }
                }
                other => {
                    return Err(Fail::Step(format!(
                        "{} refused the decision: {other:?}",
                        bound.pane
                    )));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::try_pack::model::ROOM_KEYS;

    #[test]
    fn every_key_a_room_scene_may_press_has_its_bytes_and_nothing_else_does() {
        for (key, _) in ROOM_KEYS {
            assert!(room_key_bytes(key).is_some(), "{key} has no bytes");
        }
        assert_eq!(room_key_bytes("y"), None, "no letter answers a card");
        assert_eq!(room_key_bytes("accept"), None);
    }

    #[test]
    fn the_leader_keys_are_sent_as_one_write_in_the_order_a_person_presses_them() {
        assert_eq!(room_key_bytes("ctrl_x_o"), Some(&b"\x18o"[..]));
        assert_eq!(room_key_bytes("ctrl_x_j"), Some(&b"\x18j"[..]));
    }

    #[test]
    fn a_choice_is_the_answer_of_its_cards_own_pair() {
        use RoomChoice::{Accept, Decline, KeepOff, TurnOn};
        assert_eq!(room_answer(TurnOn), Answer::Yes);
        assert_eq!(room_answer(Accept), Answer::Yes);
        assert_eq!(room_answer(KeepOff), Answer::No);
        assert_eq!(room_answer(Decline), Answer::No);
    }

    #[test]
    fn an_actor_starts_with_its_declared_names_and_no_word_about_rooms_being_on() {
        for (actor, operator, _) in PEOPLE {
            let files = user_files(actor);
            assert_eq!(files.len(), 1);
            let (path, text) = &files[0];
            assert_eq!(path, &PathBuf::from("config.toml"));
            assert!(text.contains(&format!("operator = \"{operator}\"")));
            assert!(!text.contains("enabled"), "rooms must start off: {text}");
        }
        assert!(user_files("stranger").is_empty());
    }

    #[test]
    fn the_shipped_room_pack_is_a_plan_this_player_can_play() {
        let catalog = RoomCatalog::embedded().expect("pack");
        let plan = catalog.plan(None).expect("plan");
        refuse_unplayable(&plan).expect("playable");
    }

    #[test]
    fn scene_15_starts_design_and_scene_9_does_not() {
        let catalog = RoomCatalog::embedded().expect("pack");
        let plan = catalog.plan(None).expect("plan");
        let named: Vec<Vec<&str>> = plan.scenes().iter().map(|s| actors_of(s)).collect();
        assert_eq!(named[0], ["dev", "test", "docs"]);
        assert!(named[1].contains(&"design"));
        let rows = console_rows(&plan, None);
        assert_eq!(rows[0].watch, "dev, test, docs");
        assert!(rows[1].watch.starts_with("window 2: design"));
    }

    #[test]
    fn a_plan_with_a_step_the_player_does_not_play_is_refused_before_anything_starts() {
        let scene: RoomScene = serde_json::from_str(
            r#"{"version": 2, "id": 9, "scene": "x", "requires": [],
                "playbook": {"type": "t", "expect": "e", "proves": "p"},
                "steps": [{"side": "dev", "await": {"kind": "ask", "as": "a", "timeout_ms": 1000}}],
                "personas": {}}"#,
        )
        .expect("a scene");
        let refused = refuse_unplayable(&RoomPlan::of(vec![&scene])).expect_err("refused");
        assert!(refused.contains("Nothing was started."), "{refused}");
    }
}
