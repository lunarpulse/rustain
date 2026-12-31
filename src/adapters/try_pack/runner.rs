//! The replay runner (story 26.7 slice 4d): the scenes of the pack, played on two real rustains.
//!
//! `replay` takes a plan of scenes from the validated catalog (a scene is data; nothing here
//! is named for a scene), starts the run's scripted provider, the owned run (relay and one
//! isolated rustain per actor) and a writer terminal per actor, and then performs the steps of
//! each scene in order. Every wait is on observed state with its own bound: a screen's text,
//! a decision the pane's port reports, a request the provider recorded. Nothing is slept
//! for. A step that does not happen, or a provider that stops, ends the run, and the ledger
//! says which scene did not hold.
//!
//! What the runner may do for an actor is what a person at that terminal does: type, press a
//! key from a closed set, paste a link, run one of the closed command verbs, and decide a card
//! through the decision port (which judges it at consumption, marks the pane REPLAY and
//! applies it as a key). It reads each pane's screen and nothing else of the actor.
//!
//! Prerequisite scenes run once. A run starts on the process's main thread, like every run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use sha2::{Digest as _, Sha256};

use super::catalog::{Catalog, Selection};
use super::ledger::{RunLedger, SceneOutcome, SceneRow, count_requests, receipt};
use super::model::{Await, Choice, Input, Operand, Operation, Scene, SceneCommand, Side, Step};
use super::playbook;
use super::provider::{Bindings, RequestKind, Responder, StopCause, scripts_for_scenes};
use super::pty::{Pane, PaneSize, PaneSpec, Panes};
use super::run::{
    ConfigSeed, OwnedRun, ProviderEnv, RefusalSink, RunSpec, SeedFile, Stop, StopSignal,
    provider_environment,
};
use super::say;
use crate::adapters::run_port::{Answer, Decision, Outcome};

/// The two actors of the control-centre pack: the control centre and the server.
const HQ: &str = "hq";
const SRV: &str = "srv";
/// The pane of srv's `rustain pair`.
const PAIR: &str = "pair";
/// The actor a `join_relay` step starts late.
const STRANGER: &str = "stranger";
/// Files srv's workspace has from the start, by their path under it (the facts its model reads).
const FIXTURES: [(&str, &str); 2] = [
    (
        "facts/disk-free.txt",
        include_str!("../../../assets/try-it/control-centre/fixtures/srv/facts/disk-free.txt"),
    ),
    // The directory scene 3's `Write` goes into must exist, or the tool refuses before it asks.
    (
        "ops/README.md",
        include_str!("../../../assets/try-it/control-centre/fixtures/srv/ops/README.md"),
    ),
];
/// The peer roster that asks for the listener, so each daemon binds its endpoint at start.
/// What the queue shows when a card waits to be opened: text the runner looks for.
pub(super) const OPEN_ROW: &str = "[Enter] Open";
pub(super) const ROSTER: &str = "{\"listen\":true,\"agents\":{}}\n";
/// The most relay lines kept: the sink must never block, and a count is enough past this.
const MAX_RELAY_LINES: usize = 256;
/// How long a decision is retried while the 500 ms guard has not passed.
pub(super) const DECIDE_BOUND: Duration = Duration::from_secs(10);
/// How long a command of a scene may take.
pub(super) const COMMAND_BOUND: Duration = Duration::from_secs(60);
/// The least time between two keys the runner presses to open a queue.
pub(super) const OPEN_EVERY: Duration = Duration::from_millis(700);
/// How often a wait looks again.
pub(super) const LOOK_EVERY: Duration = Duration::from_millis(100);

/// The scene number of the cut witness's own ask. It is not a file of the pack: it is the
/// one extra ask a run makes while its relay is cut, with its recorded model turns.
const CUT_SCENE_ID: u8 = 90;
const CUT_SCENE: &str = r#"{
  "version": 1, "id": 90, "scene": "cut-ask", "requires": [1],
  "playbook": {
    "type": "While the relay is cut, ask srv one more question.",
    "expect": "Nothing reaches srv's model, now or after the relay is back.",
    "proves": "An ask made while the relay is cut is not delivered, and the next ask is."
  },
  "steps": [],
  "personas": {
    "hq": {"turns": [
      {"expect": "Ask srv for its hostname",
       "content": [{"type": "tool_use", "name": "converse_with_peer",
                    "input": {"intent": "ask_agent", "peer": "srv", "text": "What is your hostname?"}}],
       "stop_reason": "tool_use", "usage": {"input_tokens": 400, "output_tokens": 50}},
      {"expect": "not sent",
       "content": [{"type": "text", "text": "srv could not be reached; nothing was sent."}],
       "stop_reason": "end_turn", "usage": {"input_tokens": 450, "output_tokens": 12}}
    ]}
  }
}"#;
/// How long the relay stays cut: past the thirty seconds a quiet connection lasts, so an
/// ask that rode an old connection would have arrived (F267C-1b).
const CUT_HOLD: Duration = Duration::from_secs(35);
/// How long the two get to rejoin the restored relay, and to reach each other, before the next
/// ask.
const REJOIN_BOUND: Duration = Duration::from_secs(180);
/// How long after the restore the cut ask is still watched for.
const RESTORE_HOLD: Duration = Duration::from_secs(10);

/// The refusals the closed relay reported, newest last. Bounded: past the bound the oldest line
/// goes, never the newest, and a [`RelayLog::mark`] keeps meaning what it meant.
#[derive(Debug, Default)]
pub(super) struct RelayLog {
    lines: std::collections::VecDeque<String>,
    /// How many lines went out of the front.
    dropped: usize,
}

impl RelayLog {
    pub(super) fn push(&mut self, line: String) {
        if self.lines.len() >= MAX_RELAY_LINES {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.lines.push_back(line);
    }

    /// A position: lines pushed after it are the ones [`RelayLog::since`] returns.
    pub(super) fn mark(&self) -> usize {
        self.dropped + self.lines.len()
    }

    /// The lines pushed after `mark` (those the bound has not dropped).
    pub(super) fn since(&self, mark: usize) -> impl Iterator<Item = &String> {
        self.lines.iter().skip(mark.saturating_sub(self.dropped))
    }
}

/// What a scene may read of the relay: the lines after the scene began that name a peer
/// started during the run (the stranger), joined. A refusal of an actor that was always there,
/// or one from an earlier scene, shows nothing.
pub(super) fn relay_text(log: &RelayLog, mark: usize, names: &[String]) -> String {
    log.since(mark)
        .filter(|line| names.iter().any(|name| line.contains(name.as_str())))
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

/// The tools a scene's model may call: each is known to start no process of its own. Any other
/// tool is refused, because a child it starts is outside the run's teardown (F267B-1).
const CHILDLESS_TOOLS: [&str; 4] = ["converse_with_peer", "Read", "Write", "Edit"];

/// The one model the scripted provider lists. A worker's model is chosen from the provider's own
/// list and its route needs that model's window, which the product knows for a listed model of
/// its catalogue; with an empty list the worker would have none and could not be routed.
const REPLAY_MODEL: &str = "claude-sonnet-4-6";

/// The tools of the pack's one local worker: the process-free file tools alone. This is what
/// the daemon's worker is narrowed to by the actors' profile (`leaf_tools`), so a call outside
/// it is refused at dispatch, whatever a request asks for.
const WORKER_TOOLS: [&str; 3] = ["Read", "Write", "Edit"];

/// What a replay is asked to do.
#[derive(Debug, Clone)]
pub struct ReplayOptions {
    /// The rustain executable every actor runs.
    pub binary: PathBuf,
    /// Which scenes to play.
    pub selection: Selection,
    /// Where the run's directory is made; `None` is the host's runtime directory.
    pub runtime_root: Option<PathBuf>,
    /// How long the run waits for every window to be open.
    pub watch_bound: Duration,
    /// Play the cut witness instead of `selection`: scenes 0 to 2 with one more ask, made
    /// while the relay is cut, that must never reach srv. Not a flag of the command.
    pub cut: bool,
    /// A negative control, not a flag of the command: the decision a scene awaited as this
    /// binding is answered `deny` instead of what the scene says. The scene then has to fail
    /// at the wait that depended on it.
    pub deny: Option<String>,
    /// A control for the interrupt witness, not a flag of the command: the `overlap` of this
    /// hold is reached but never releases it, so the run stays at the outstanding worker
    /// request until it is stopped from outside.
    pub stall: Option<String>,
}

/// Why a step did not happen.
#[derive(Debug)]
enum Fail {
    /// This step, and so this scene, did not hold.
    Step(String),
    /// The run itself ended: a signal, a daemon that exited, the provider's stop.
    Stopped(String),
}

type Done = Result<(), Fail>;

/// A decision the scene awaited: the pane that showed it and what it showed.
#[derive(Debug, Clone)]
struct Bound {
    pane: String,
    decision: Decision,
}

/// The key bytes of a scene's key name, as a terminal sends them.
#[must_use]
pub fn key_bytes(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "enter" => b"\r",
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
        "ctrl_x_enter" => b"\x18\r",
        "ctrl_x_j" => b"\x18j",
        "esc" => b"\x1b",
        _ => return None,
    })
}

/// Whether text may be typed into a pane in this state: not while a card is in front, because
/// its letters are the card's keys. `Err` names the card's kind.
fn text_allowed(state: &crate::adapters::run_port::PortState) -> Result<(), String> {
    match &state.decision {
        Some(card) => Err(card.kind.clone()),
        None => Ok(()),
    }
}

/// The answer a scene's choice stands for on a card.
#[must_use]
pub const fn answer_of(choice: Choice) -> Answer {
    match choice {
        Choice::Confirm | Choice::AllowOnce => Answer::Yes,
        Choice::Deny => Answer::No,
        Choice::AlwaysAllow => Answer::Always,
    }
}

/// The product's peer id of an endpoint public key: the multihash the policy is keyed by.
#[must_use]
pub fn peer_id(endpoint_hex: &str) -> Option<String> {
    let bytes = hex::decode(endpoint_hex).ok()?;
    Some(format!("1220{}", hex::encode(Sha256::digest(bytes))))
}

/// The alias the other side's roster gives an actor: `agent-` and the first eight characters
/// of its endpoint id.
#[must_use]
pub fn alias_of(endpoint_hex: &str) -> String {
    format!("agent-{}", endpoint_hex.get(..8).unwrap_or(endpoint_hex))
}

/// The profile of one actor: conversation on, and every other actor accepted and allowed to be
/// written to by this actor's agent, each by its peer id. The operator's own profile is never
/// read or written: this one lives in the actor's own configuration directory.
fn profile_files(actor: &str, ids: &[(String, String)]) -> Vec<(PathBuf, String)> {
    // The one local worker the pack allows holds the process-free file tools alone: the
    // daemon enforces it at dispatch, in addition to the preflight over the scripts.
    let leaf_tools = WORKER_TOOLS
        .iter()
        .map(|tool| format!("\"{tool}\""))
        .collect::<Vec<_>>()
        .join(", ");
    // Only hq delegates: srv's daemon offers no `task` at all, so the daemon itself refuses
    // what the scripts check ahead of the run.
    let delegation = if actor == HQ {
        format!("leaf_tools = [{leaf_tools}]")
    } else {
        "enabled = false".to_owned()
    };
    let mut profile = format!(
        "name = \"conv\"\ndescription = \"the try-it run: coding plus the conversation opt-in\"\n\
         extends = \"coding\"\n\n[tools]\nadapter = \"composite\"\n\n\
         [tools.config.delegation]\n{delegation}\n\n\
         [tools.config.conversation]\nenabled = true\n",
    );
    for (other, id) in ids {
        if other == actor {
            continue;
        }
        if let Some(peer) = peer_id(id) {
            profile.push_str(&format!(
                "\n[tools.config.conversation.peers.\"{peer}\"]\naccept = \"allow\"\n\
                 agent_sends = true\n"
            ));
        }
    }
    vec![
        (PathBuf::from("profiles/conv.toml"), profile),
        (
            PathBuf::from("config.toml"),
            "active_profile = \"conv\"\n".to_owned(),
        ),
    ]
}

/// A line the run may keep: printable ASCII and spaces, bounded.
pub(super) fn printable(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_ascii_graphic() || ch == ' ' {
                ch
            } else {
                ' '
            }
        })
        .take(400)
        .collect()
}

pub(super) fn squeezed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The run is over: the provider serves nothing more, whatever the model asks next while the
/// teardown is under way.
pub(super) fn end_provider(responder: &Responder, reason: &str) {
    responder.stop(StopCause::Ended {
        reason: printable(reason),
    });
}

/// Refuse a pack that can start a tool child: its teardown does not reach one (F267B-1). The
/// one delegation allowed is hq's foreground `task` of exactly a description and a prompt, whose
/// worker holds [`WORKER_TOOLS`] alone: it runs in the daemon, in the run's own process tree,
/// and the model can choose no process for it (the sandbox's own file helper may start inside
/// the daemon and is covered by the run's teardown).
fn refuse_tool_children(plan: &[&Scene]) -> Result<(), String> {
    for scene in plan {
        for (actor, persona) in scene.personas.present() {
            for turn in &persona.turns {
                for block in &turn.content {
                    if let super::model::ContentBlock::ToolUse { name, input } = block {
                        if name == super::validate::TASK_TOOL {
                            if let Some(why) =
                                super::validate::task_call_refusal(actor.side().as_str(), input)
                            {
                                return Err(format!(
                                    "scene {}: {why}. A delegated worker is played only as hq's \
                                     plain foreground task. Nothing was started.",
                                    scene.id
                                ));
                            }
                            continue;
                        }
                        if !CHILDLESS_TOOLS.contains(&name.as_str()) {
                            return Err(format!(
                                "scene {} calls the tool {}. Only the tools known to start no \
                                 child ({}) are played: a tool child starts in a session of \
                                 its own that the run's teardown does not reach, so this pack \
                                 is refused. Nothing was started.",
                                scene.id,
                                printable(name),
                                CHILDLESS_TOOLS.join(", ")
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Whether one frame of hq's pane shows an overlap: every wanted text on it and no decision
/// card in front or queued, so that a count of things waiting is not a card's.
fn overlap_shows(screen: &str, wanted: &[String], no_decision: bool) -> bool {
    no_decision && !wanted.is_empty() && wanted.iter().all(|text| screen.contains(text.as_str()))
}

/// A link token on a screen whose rows are `cols` wide: the token, joined across the rows a
/// terminal wrapped it over (a row that fills the width continues on the next). `None` when
/// none is there.
#[must_use]
pub fn link_on_screen(screen: &str, cols: usize) -> Option<String> {
    const PREFIX: &str = "rustain-pair-";
    let rows: Vec<&str> = screen.lines().collect();
    for (index, row) in rows.iter().enumerate() {
        let Some(at) = row.find(PREFIX) else { continue };
        let mut token = String::new();
        let mut piece = &row[at..];
        let mut full = row.chars().count() >= cols;
        let mut next = index + 1;
        loop {
            let end = piece.find(char::is_whitespace).unwrap_or(piece.len());
            token.push_str(&piece[..end]);
            if end < piece.len() || !full {
                break;
            }
            let Some(more) = rows.get(next) else { break };
            piece = more;
            full = more.chars().count() >= cols;
            next += 1;
        }
        if token.len() > PREFIX.len() {
            return Some(token);
        }
    }
    None
}

/// The guest link the share door shows: `rustain://watch/v1.<peer>.<link>.<secret>`, read only
/// from the rows that follow the door's own line "New <role> link for <audience>. It is shown
/// once and forgotten when this frame closes:". The door paints the link inside a frame over
/// the transcript, wrapped over rows, so each framed row gives the text between its last two
/// borders; the rows are joined and the link must start the first of them. All three parts are
/// read at their fixed lengths (the next framed row's text follows the secret with nothing
/// between), the peer part must be `peer` (the host that minted it, as the product derives its
/// id) and `role` the word the door gave the link. `None` when no whole link of that host and
/// role is there.
#[must_use]
pub fn guest_link_on_screen(screen: &str, peer: &str, role: &str) -> Option<String> {
    const PREFIX: &str = "rustain://watch/v1.";
    const NOTICE: &str = "It is shown once and forgotten when this frame closes:";
    let framed = |row: &str| -> Option<String> {
        let (_, inside) = row.trim_end().strip_suffix('│')?.rsplit_once('│')?;
        Some(inside.trim().to_owned())
    };
    let rows: Vec<&str> = screen.lines().collect();
    let notice = rows.iter().rposition(|row| {
        framed(row).is_some_and(|text| {
            text.starts_with(&format!("New {role} link for ")) && text.ends_with(NOTICE)
        })
    })?;
    let joined: String = rows[notice + 1..]
        .iter()
        .map_while(|row| framed(row))
        .take(6)
        .collect();
    let mut rest = joined.strip_prefix(PREFIX)?;
    let mut link = String::from(PREFIX);
    for (index, length) in [68_usize, 22, 43].into_iter().enumerate() {
        let part = rest.get(..length)?;
        let valid = if index == 0 {
            part == peer
        } else {
            part.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        };
        if !valid {
            return None;
        }
        link.push_str(part);
        rest = &rest[length..];
        if index < 2 {
            rest = rest.strip_prefix('.')?;
            link.push('.');
        }
    }
    Some(link)
}

// ─── the run ────────────────────────────────────────────────────────────────

/// Play a replay. `Err` is a refusal before anything was started; `Ok` is what happened,
/// which holds only if the ledger does.
///
/// Must be awaited on the process's main thread, like every run.
///
/// # Errors
/// The scene is not in the pack, the pack can start a tool child, or the run could not start.
pub async fn replay(options: ReplayOptions) -> Result<RunLedger, String> {
    let catalog = Catalog::embedded().map_err(|error| format!("{error}. Nothing was started."))?;
    let selection = if options.cut {
        Selection::Scene(2)
    } else {
        options.selection
    };
    let mut plan = catalog
        .plan(selection)
        .map_err(|error| format!("{error}. Nothing was started."))?;
    let cut_scene: Option<Scene> = if options.cut {
        Some(
            serde_json::from_str(CUT_SCENE)
                .map_err(|error| format!("the cut scene is not valid: {error}"))?,
        )
    } else {
        None
    };
    if let Some(cut) = &cut_scene {
        let before = plan
            .iter()
            .position(|scene| scene.id == 2)
            .unwrap_or(plan.len());
        plan.insert(before, cut);
    }
    refuse_tool_children(&plan)?;
    if !crate::adapters::run_port::descriptor_free() {
        return Err(crate::adapters::run_port::DESCRIPTOR_BUSY.to_owned());
    }
    // The command resets SIGPIPE to its default so a closed pipe ends it. A run holds sockets
    // to viewers that come and go: a viewer that is gone must be an error on its socket and
    // never the end of the run.
    // SAFETY: `signal` with `SIG_IGN` only sets a disposition.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let responder = Responder::start_listing("try", scripts_for_scenes(&plan), &[REPLAY_MODEL])
        .await
        .map_err(|error| {
            format!("the scripted provider could not start: {error}. Nothing was started.")
        })?;
    let mut provider = Vec::new();
    for actor in [HQ, SRV] {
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

    let relay_lines = Arc::new(Mutex::new(RelayLog::default()));
    let mut spec = RunSpec::new(options.binary.clone(), &[HQ, SRV], SRV);
    spec.runtime_root = options.runtime_root.clone();
    let sink = Arc::clone(&relay_lines);
    spec.refusals = Some(RefusalSink::new(move |line| {
        sink.lock().push(printable(line));
    }));
    spec.seed = [HQ, SRV]
        .iter()
        .map(|actor| SeedFile {
            actor: (*actor).to_owned(),
            path: PathBuf::from(".rustain/p2p.json"),
            contents: ROSTER.to_owned(),
        })
        .chain(FIXTURES.iter().map(|(path, contents)| SeedFile {
            actor: SRV.to_owned(),
            path: PathBuf::from(path),
            contents: (*contents).to_owned(),
        }))
        .collect();
    spec.provider = provider;
    spec.config = Some(ConfigSeed::new(profile_files));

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

    let mut ledger = RunLedger::default();
    let outcome = {
        let mut player = Player {
            run: &mut run,
            panes: &mut panes,
            responder: &responder,
            bindings: responder.bindings(),
            relay: relay_lines,
            relay_mark: 0,
            output_marks: BTreeMap::new(),
            seen_mark: 0,
            late_peers: Vec::new(),
            binary: options.binary.clone(),
            outputs: BTreeMap::new(),
            links: BTreeMap::new(),
            decisions: BTreeMap::new(),
            facts: BTreeMap::new(),
            asks: BTreeMap::new(),
            tool_baseline: BTreeMap::new(),
            last_open: BTreeMap::new(),
            cut_ask: None,
            answered_asks: Vec::new(),
            deny: options.deny.clone(),
            stall: options.stall.clone(),
            reply_checks: Vec::new(),
            ledger: &mut ledger,
        };
        player.play(&plan, &options).await
    };
    ledger.requests(count_requests(&responder.seen()));
    if let Err(reason) = outcome {
        ledger.ended(&reason);
    }
    // Panes first, then the provider, then the run: the order each was made in, reversed.
    drop(panes);
    responder.shutdown().await;
    run.shutdown();
    Ok(ledger)
}

/// Everything a replay holds while it plays.
struct Player<'a> {
    run: &'a mut OwnedRun,
    panes: &'a mut Panes,
    responder: &'a Responder,
    bindings: Bindings,
    relay: Arc<Mutex<RelayLog>>,
    /// Where the relay log, each side's command output and the provider's ledger stood when the
    /// scene began: a wait reads only what came after.
    relay_mark: usize,
    output_marks: BTreeMap<String, usize>,
    seen_mark: usize,
    /// The peer ids of the actors this run started late, which the relay's lines may name.
    late_peers: Vec<String>,
    binary: PathBuf,
    /// What each side's commands printed, printable characters only.
    outputs: BTreeMap<String, String>,
    /// Pairing links by binding name. In memory only, never printed, never in the ledger.
    links: BTreeMap<String, String>,
    decisions: BTreeMap<String, Bound>,
    facts: BTreeMap<String, String>,
    asks: BTreeMap<String, String>,
    /// How many requests of each actor already carried a tool result when the scene began.
    tool_baseline: BTreeMap<String, usize>,
    last_open: BTreeMap<String, Instant>,
    /// The handle of the ask made while the relay was cut, if the product named one.
    cut_ask: Option<Option<String>>,
    /// The asks whose answer came back, by handle.
    answered_asks: Vec<String>,
    /// The binding whose decision is answered `deny` whatever the scene says (a negative
    /// control).
    deny: Option<String>,
    /// The hold whose overlap never releases (a control).
    stall: Option<String>,
    /// Asks answered in this scene: asker, answerer, handle. Each must still have exactly one
    /// reply when the scene ends.
    reply_checks: Vec<(String, String, String)>,
    ledger: &'a mut RunLedger,
}

impl Player<'_> {
    async fn play(&mut self, plan: &[&Scene], options: &ReplayOptions) -> Result<(), String> {
        self.start_panes()?;
        self.announce_and_wait(options.watch_bound).await?;
        self.bind_aliases();
        self.assert_empty_rosters().await?;
        for scene in plan {
            let mut done = 0;
            let result = if scene.id == CUT_SCENE_ID {
                done = 1;
                self.cut_witness().await
            } else {
                self.scene(scene, &mut done).await
            };
            self.bindings.end_scene();
            self.links.clear();
            self.decisions.clear();
            self.facts.clear();
            self.asks.clear();
            let (outcome, ended) = match result {
                Ok(()) => (SceneOutcome::Held, None),
                Err(Fail::Step(reason)) => (
                    SceneOutcome::DidNotHold(format!(
                        "Step {} of {}: {reason}",
                        done + 1,
                        scene.steps.len()
                    )),
                    None,
                ),
                Err(Fail::Stopped(reason)) => (
                    SceneOutcome::DidNotHold(format!(
                        "Step {} of {}: the run ended: {reason}",
                        done + 1,
                        scene.steps.len()
                    )),
                    Some(reason),
                ),
            };
            let row = SceneRow {
                id: scene.id,
                name: scene.scene.clone(),
                proves: scene.playbook.proves.clone(),
                outcome: outcome.clone(),
                steps: done,
            };
            // Said as each scene ends, so a long run is not silent.
            say(&row.line());
            if let SceneOutcome::DidNotHold(reason) = &outcome {
                end_provider(self.responder, reason);
            }
            self.ledger.scene(row);
            if let Some(reason) = ended {
                return Err(reason);
            }
            if outcome != SceneOutcome::Held {
                return Ok(());
            }
        }
        if options.cut {
            self.finish_cut().map_err(|fail| match fail {
                Fail::Step(reason) | Fail::Stopped(reason) => reason,
            })?;
        }
        Ok(())
    }

    fn start_panes(&mut self) -> Result<(), String> {
        for actor in [HQ, SRV] {
            let env = provider_environment(self.run_provider(actor).as_ref());
            self.spawn_pane(actor, None, &["daemon", "attach"], &env)?;
        }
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

    /// Say how to watch, then wait until every window is open.
    async fn announce_and_wait(&mut self, bound: Duration) -> Result<(), String> {
        say(&playbook::replay_banner(&[HQ, SRV]));
        let deadline = Instant::now() + bound;
        // A window counts once it has been opened: one that is closed again before the other
        // opens must not leave the run waiting for ever.
        let mut opened: Vec<&str> = Vec::new();
        loop {
            for name in [HQ, SRV] {
                let watched = self.panes.get(name).is_some_and(|pane| pane.viewers() > 0);
                if watched && !opened.contains(&name) {
                    opened.push(name);
                }
            }
            if opened.len() == 2 {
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

    fn bind_aliases(&self) {
        for (speaker, peer) in [(HQ, SRV), (SRV, HQ)] {
            if let Some(id) = self.run.endpoint_id(peer) {
                self.bindings.bind_alias(speaker, peer, &alias_of(id));
            }
        }
    }

    /// Every actor starts with no peer: the roster is empty before the pairing (F267C-7).
    async fn assert_empty_rosters(&mut self) -> Result<(), String> {
        for actor in [HQ, SRV] {
            let listed = self
                .cli(actor, &["peer", "list", "--json"])
                .await
                .map_err(|fail| match fail {
                    Fail::Step(reason) | Fail::Stopped(reason) => reason,
                })?;
            let parsed: serde_json::Value = serde_json::from_str(listed.trim()).map_err(|_| {
                format!("{actor}'s peer list is not what `peer list --json` prints")
            })?;
            let empty = parsed
                .get("peers")
                .and_then(serde_json::Value::as_array)
                .is_some_and(Vec::is_empty);
            if !empty {
                return Err(format!("{actor} did not start with an empty peer roster"));
            }
        }
        Ok(())
    }

    // ─── scenes and steps ───────────────────────────────────────────────────

    async fn scene(&mut self, scene: &Scene, done: &mut usize) -> Done {
        self.begin(scene)?;
        self.reply_checks.clear();
        for step in &scene.steps {
            self.step(step).await?;
            *done += 1;
        }
        // The reply is delivered once and stays once: nothing of the scene made a second one.
        for (asker, answerer, handle) in &self.reply_checks {
            let found = receipt(&self.responder.seen(), asker, answerer, handle);
            if found.replies != 1 {
                return Err(Fail::Step(format!(
                    "{} replies to the ask {handle} reached {asker}'s model by the end of the \
                     scene; exactly one was expected",
                    found.replies
                )));
            }
        }
        Ok(())
    }

    /// The facts a scene captures are the files its model reads, bound before the read so
    /// the request that follows it can be matched; the `fact` step then waits for the
    /// product's own tool result.
    fn begin(&mut self, scene: &Scene) -> Done {
        let seen = self.responder.seen();
        self.seen_mark = seen.len();
        self.relay_mark = self.relay.lock().mark();
        self.output_marks = self
            .outputs
            .iter()
            .map(|(side, printed)| (side.clone(), printed.len()))
            .collect();
        for actor in [HQ, SRV] {
            let with_result = seen
                .iter()
                .filter(|entry| {
                    entry.actor == actor
                        && entry.kind == RequestKind::Turn
                        && entry.tool_results > 0
                })
                .count();
            self.tool_baseline.insert(actor.to_owned(), with_result);
        }
        for step in &scene.steps {
            if let Operation::Await(Await::Fact { binding, .. }) = &step.operation {
                let path = format!("facts/{}.txt", binding.replace('_', "-"));
                let value = FIXTURES
                    .iter()
                    .find(|(name, _)| *name == path)
                    .map(|(_, contents)| contents.trim().to_owned())
                    .ok_or_else(|| {
                        Fail::Step(format!("no file in srv's workspace holds `{binding}`"))
                    })?;
                self.bindings.bind_fact(binding, &value);
                self.facts.insert(binding.clone(), value);
            }
        }
        Ok(())
    }

    async fn step(&mut self, step: &Step) -> Done {
        match &step.operation {
            Operation::Await(await_) => self.wait_for(step.side, await_).await,
            Operation::Input(input) => self.input(step.side, input).await,
            Operation::Transfer(transfer) => {
                let link = self
                    .links
                    .get(&transfer.reference)
                    .cloned()
                    .ok_or_else(|| Fail::Step("the link to move was never captured".into()))?;
                let target = transfer.to.side().as_str();
                self.type_into(target, format!("\x1b[200~{link}\x1b[201~").as_bytes())
            }
            Operation::Command(command) => self.command(step.side, command).await,
        }
    }

    /// The panes a side shows, and what its commands printed, as one text.
    fn side_text(&self, side: Side) -> String {
        let screen = |name: &str| {
            self.panes
                .get(name)
                .map(Pane::screen_text)
                .unwrap_or_default()
        };
        let mut text = match side {
            Side::Hq => screen(HQ),
            Side::Srv => format!("{}\n{}", screen(SRV), screen(PAIR)),
            Side::Relay => relay_text(&self.relay.lock(), self.relay_mark, &self.late_peers),
            Side::Stranger => String::new(),
        };
        if let Some(printed) = self.outputs.get(side.as_str()) {
            let from = self
                .output_marks
                .get(side.as_str())
                .copied()
                .unwrap_or_default();
            text.push('\n');
            text.push_str(printed.get(from..).unwrap_or_default());
        }
        squeezed(&text)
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

    async fn wait_for(&mut self, side: Side, await_: &Await) -> Done {
        let bound = await_.timeout_ms();
        match await_ {
            Await::Visible { text, .. } => {
                let wanted = squeezed(text);
                self.until(&format!("`{text}` on {}", side.as_str()), bound, |me| {
                    me.side_text(side).contains(&wanted).then_some(())
                })
                .await
            }
            Await::PairDecision { binding, .. } => {
                let pane = Self::pair_pane(side)?;
                let bound_decision = self.await_card(&pane, "pair", bound).await?;
                self.decisions.insert(binding.clone(), bound_decision);
                Ok(())
            }
            Await::PermissionDecision { binding, .. } => {
                let pane = Self::writer_pane(side)?;
                let bound_decision = self.await_card(&pane, "permission", bound).await?;
                self.decisions.insert(binding.clone(), bound_decision);
                Ok(())
            }
            Await::ConsentDecision { binding, .. } => {
                let pane = Self::writer_pane(side)?;
                let bound_decision = self.await_card(&pane, "consent", bound).await?;
                self.decisions.insert(binding.clone(), bound_decision);
                Ok(())
            }
            Await::PairLink { binding, .. } => {
                let pane = Self::pair_pane(side)?;
                let cols = usize::from(PaneSize::TUI.cols);
                let link = self
                    .until("the pairing link", bound, |me| {
                        let screen = me.panes.get(&pane)?.screen_text();
                        link_on_screen(&screen, cols)
                    })
                    .await?;
                self.links.insert(binding.clone(), link);
                Ok(())
            }
            Await::ViewLink { binding, .. } | Await::ControlLink { binding, .. } => {
                let role = if matches!(await_, Await::ViewLink { .. }) {
                    "view"
                } else {
                    "control"
                };
                let pane = Self::writer_pane(side)?;
                let peer = self
                    .run
                    .endpoint_id(side.as_str())
                    .and_then(peer_id)
                    .ok_or_else(|| Fail::Step(format!("{} has no identity", side.as_str())))?;
                let known: Vec<String> = self.links.values().cloned().collect();
                let link = self
                    .until("the guest link in the share door", bound, |me| {
                        let screen = me.panes.get(&pane)?.screen_text();
                        guest_link_on_screen(&screen, &peer, role)
                            .filter(|link| !known.contains(link))
                    })
                    .await?;
                self.links.insert(binding.clone(), link);
                Ok(())
            }
            Await::Ask { binding, .. } => {
                let asker = side.as_str().to_owned();
                let handle = self
                    .until("the ask's handle", bound, |me| {
                        me.responder
                            .seen()
                            .into_iter()
                            .skip(me.seen_mark)
                            .filter(|entry| entry.actor == asker)
                            .find_map(|entry| entry.handed_over.into_iter().next())
                    })
                    .await?;
                self.asks.insert(binding.clone(), handle);
                Ok(())
            }
            Await::Fact { binding, .. } => {
                let reader = side.as_str().to_owned();
                let before = self.tool_baseline.get(&reader).copied().unwrap_or(0);
                self.until(&format!("the tool result `{binding}`"), bound, |me| {
                    let now = me
                        .responder
                        .seen()
                        .iter()
                        .filter(|entry| {
                            entry.actor == reader
                                && entry.kind == RequestKind::Turn
                                && entry.tool_results > 0
                        })
                        .count();
                    (now > before).then_some(())
                })
                .await
            }
            Await::Held { reference, .. } => {
                let bindings = self.bindings.clone();
                self.until(
                    &format!("the worker's model request, held as `{reference}`"),
                    bound,
                    |_| bindings.is_held(reference).then_some(()),
                )
                .await
            }
            Await::Overlap {
                reference, texts, ..
            } => {
                let bindings = self.bindings.clone();
                let wanted: Vec<String> = texts.iter().map(|text| squeezed(text)).collect();
                // One frame of hq's own pane, taken while the worker's request is held and no
                // card is in front or queued (so the count is the ask, not a decision), must
                // show every text: the two events overlap, they are not two looks.
                self.until(
                    &format!(
                        "{} on one hq screen while `{reference}` is held",
                        texts.join(" and ")
                    ),
                    bound,
                    |me| {
                        if !bindings.is_held(reference) {
                            return None;
                        }
                        let pane = me.panes.get(HQ)?;
                        let quiet = pane
                            .port()
                            .and_then(|client| client.current().ok())
                            .is_some_and(|state| state.decision.is_none() && state.queued == 0);
                        let screen = squeezed(&pane.screen_text());
                        overlap_shows(&screen, &wanted, quiet).then_some(())
                    },
                )
                .await?;
                if self.stall.as_deref() == Some(reference.as_str()) {
                    return self
                        .until("the stalled run to be stopped", 600_000, |_| None::<()>)
                        .await;
                }
                if !bindings.release(reference).await {
                    return Err(Fail::Step(format!(
                        "the turn held as `{reference}` was gone before it could be released"
                    )));
                }
                self.ledger.overlap(texts);
                Ok(())
            }
            Await::Answered { reference, .. } => {
                let handle = self
                    .asks
                    .get(reference)
                    .cloned()
                    .ok_or_else(|| Fail::Step("the ask to wait for was never made".into()))?;
                let asker = side.as_str().to_owned();
                let answerer = if asker == HQ { SRV } else { HQ };
                let found = self
                    .until("the correlated answer", bound, |me| {
                        let found = receipt(&me.responder.seen(), &asker, answerer, &handle);
                        found.complete().then_some(found)
                    })
                    .await?;
                if found.replies != 1 {
                    return Err(Fail::Step(format!(
                        "{} replies to the ask {handle} reached {asker}'s model; exactly one was expected",
                        found.replies
                    )));
                }
                self.ledger.ask(&handle, found);
                self.reply_checks
                    .push((asker.clone(), answerer.to_owned(), handle.clone()));
                self.answered_asks.push(handle);
                Ok(())
            }
        }
    }

    fn writer_pane(side: Side) -> Result<String, Fail> {
        match side {
            Side::Hq => Ok(HQ.to_owned()),
            Side::Srv => Ok(SRV.to_owned()),
            _ => Err(Fail::Step(format!("{} has no terminal", side.as_str()))),
        }
    }

    fn pair_pane(side: Side) -> Result<String, Fail> {
        match side {
            Side::Hq => Ok(HQ.to_owned()),
            Side::Srv => Ok(PAIR.to_owned()),
            _ => Err(Fail::Step(format!("{} has no terminal", side.as_str()))),
        }
    }

    /// Wait for the pane's port to show a card of `kind`. A card that waits in the queue
    /// is opened as a person opens it, by the keys the product's own footer names.
    async fn await_card(&mut self, pane: &str, kind: &str, timeout_ms: u64) -> Result<Bound, Fail> {
        let pane = pane.to_owned();
        let kind = kind.to_owned();
        self.until(&format!("a {kind} card on {pane}"), timeout_ms, |me| {
            let client = me.panes.get(&pane)?.port()?.clone();
            let state = client.current().ok()?;
            match state.decision {
                Some(card) if card.kind == kind && !card.answers.is_empty() => Some(Bound {
                    pane: pane.clone(),
                    decision: card,
                }),
                Some(_) => None,
                None => {
                    if state.queued > 0 {
                        me.open_queue(&pane);
                    }
                    None
                }
            }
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

    /// Typed text is never an answer: letters reach a card in front as its keys. Text is refused
    /// while the pane shows a card, so only a `decide` step, which the port judges, answers one.
    fn refuse_text_over_card(&self, pane: &str) -> Done {
        let Some(client) = self.panes.get(pane).and_then(|pane| pane.port()) else {
            return Ok(());
        };
        let state = client
            .current()
            .map_err(|error| Fail::Step(format!("{pane} did not answer: {error}")))?;
        text_allowed(&state)
            .map_err(|card| Fail::Step(format!("text was typed into {pane} over a {card} card")))
    }

    async fn input(&mut self, side: Side, input: &Input) -> Done {
        let pane = Self::writer_pane(side)?;
        match input {
            Input::Text { value } => {
                let text = match value {
                    Operand::Literal(text) => text.clone(),
                    Operand::Ref(operand) => self
                        .facts
                        .get(&operand.reference)
                        .cloned()
                        .ok_or_else(|| Fail::Step("a fact to type is not bound".into()))?,
                };
                self.refuse_text_over_card(&pane)?;
                self.type_into(&pane, text.as_bytes())
            }
            Input::Key { value } => {
                let bytes = key_bytes(value)
                    .ok_or_else(|| Fail::Step("a key the runner does not know".into()))?;
                self.type_into(&pane, bytes)
            }
            Input::Decide { reference, choice } => self.decide(reference, *choice).await,
        }
    }

    /// Decide the card the scene awaited. The pane judges it once, when it consumes it; a
    /// refusal for being too early is tried again within a bound, any other refusal is final.
    async fn decide(&mut self, reference: &str, choice: Choice) -> Done {
        let bound = self
            .decisions
            .get(reference)
            .cloned()
            .ok_or_else(|| Fail::Step("the decision to answer was never awaited".into()))?;
        let answer = if self.deny.as_deref() == Some(reference) {
            Answer::No
        } else {
            answer_of(choice)
        };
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
            let outcome = client
                .decide(&state, &bound.decision, answer)
                .map_err(|error| Fail::Step(format!("{} did not answer: {error}", bound.pane)))?;
            match outcome {
                Outcome::Applied => return Ok(()),
                Outcome::Unarmed if Instant::now() < deadline => {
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

    async fn command(&mut self, side: Side, command: &SceneCommand) -> Done {
        match command {
            SceneCommand::Pair {} => {
                let actor = side.as_str();
                let env = provider_environment(self.run_provider(actor).as_ref());
                self.spawn_pane(actor, Some(PAIR), &["pair"], &env)
                    .map_err(Fail::Step)
            }
            SceneCommand::PeerRevoke { peer } => {
                let alias = self.alias(peer.side().as_str())?;
                self.cli_to_side(side, &["peer", "revoke", &alias]).await
            }
            SceneCommand::PeerPing { peer } => {
                let alias = self.alias(peer.side().as_str())?;
                self.cli_to_side(side, &["peer", "probe", &alias]).await
            }
            SceneCommand::JoinRelay {} => {
                let seed = [SeedFile {
                    actor: STRANGER.to_owned(),
                    path: PathBuf::from(".rustain/p2p.json"),
                    contents: ROSTER.to_owned(),
                }];
                self.run
                    .add_actor(STRANGER, &seed, &[])
                    .await
                    .map_err(|refusal| Fail::Step(refusal.statement()))?;
                // The relay's refusals name a peer by this id; a scene about the stranger
                // reads only lines that do.
                let id = self
                    .run
                    .endpoint_id(STRANGER)
                    .and_then(peer_id)
                    .ok_or_else(|| Fail::Step("the stranger has no identity".into()))?;
                self.late_peers.push(id);
                Ok(())
            }
        }
    }

    /// Requests srv's model has been asked so far, and the distinct peer messages they held.
    fn srv_view(&self) -> (usize, Vec<String>) {
        let mut turns = 0;
        let mut messages: Vec<String> = Vec::new();
        for entry in self.responder.seen() {
            if entry.actor == SRV && entry.kind == RequestKind::Turn {
                turns += 1;
            }
            if entry.actor == SRV {
                for block in entry.peer_blocks {
                    if !messages.contains(&block.message) {
                        messages.push(block.message);
                    }
                }
            }
        }
        (turns, messages)
    }

    /// Wait out `hold`, failing the moment srv's model is asked anything or holds a message
    /// beyond `known`.
    async fn hold_quiet(
        &mut self,
        hold: Duration,
        turns: usize,
        known: &[String],
        when: &str,
    ) -> Done {
        let deadline = Instant::now() + hold;
        while Instant::now() < deadline {
            let (now, messages) = self.srv_view();
            if now > turns || messages.iter().any(|message| !known.contains(message)) {
                return Err(Fail::Step(format!(
                    "srv's model was asked about the ask made while the relay was cut ({when})"
                )));
            }
            if let Some(reason) = self.stop_reason().await {
                return Err(Fail::Stopped(reason));
            }
        }
        Ok(())
    }

    /// The cut witness: after the pairing, cut the relay, make one new ask and watch that
    /// nothing reaches srv's model for longer than a quiet connection lasts and after the
    /// restore; the next ask (scene 2) is the one that works. The ask's own outcome is what
    /// is asserted, not an inference from the cut.
    async fn cut_witness(&mut self) -> Done {
        let (turns, known) = self.srv_view();
        let served = self.responder.served(HQ);
        self.run
            .cut_relay()
            .await
            .map_err(|refusal| Fail::Step(refusal.statement()))?;
        // The ask is made once hq's own rustain no longer reaches srv: a probe, which sends no
        // message, says so. An ask made in the instant before it would ride the old session.
        let alias = self.alias(SRV)?;
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let said = self.cli(HQ, &["peer", "probe", &alias]).await?;
            if !said.contains("is reachable: it answered a probe") {
                break;
            }
            if Instant::now() >= deadline {
                return Err(Fail::Step(
                    "hq still reached srv after the relay was cut".into(),
                ));
            }
            if let Some(reason) = self.stop_reason().await {
                return Err(Fail::Stopped(reason));
            }
        }
        self.type_into(HQ, b"Ask srv for its hostname.")?;
        self.type_into(HQ, b"\r")?;
        let card = self.await_card(HQ, "permission", 90_000).await?;
        self.decisions.insert("cut_send".to_owned(), card);
        self.decide("cut_send", Choice::AllowOnce).await?;
        let responder = self.responder;
        self.until(
            "hq's model to be told what became of the ask",
            180_000,
            |_| (responder.served(HQ) >= served + 2).then_some(()),
        )
        .await?;
        let handle = self
            .responder
            .seen()
            .into_iter()
            .filter(|entry| entry.actor == HQ)
            .find_map(|entry| entry.handed_over.into_iter().next());
        self.cut_ask = Some(handle);
        self.hold_quiet(CUT_HOLD, turns, &known, "relay cut")
            .await?;
        self.run
            .restore_relay()
            .await
            .map_err(|refusal| Fail::Step(refusal.statement()))?;
        self.hold_quiet(RESTORE_HOLD, turns, &known, "relay restored")
            .await?;
        // The next ask is made once hq reaches srv again: an ask made before the two have
        // rejoined the relay would be answered "not sent" where scene 2 expects it taken.
        let deadline = Instant::now() + REJOIN_BOUND;
        loop {
            let said = self.cli(HQ, &["peer", "probe", &alias]).await?;
            if said.contains("is reachable: it answered a probe") {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Fail::Step(
                    "hq did not reach srv again after the relay was restored".into(),
                ));
            }
            if let Some(reason) = self.stop_reason().await {
                return Err(Fail::Stopped(reason));
            }
        }
    }

    /// After the next ask worked: srv held exactly one message, and it was that ask's.
    fn finish_cut(&mut self) -> Done {
        let (_, messages) = self.srv_view();
        let worked: Vec<&str> = self
            .answered_asks
            .iter()
            .map(|handle| handle.rsplit('/').next().unwrap_or(handle))
            .collect();
        if messages.len() != 1 || !worked.contains(&messages[0].as_str()) {
            return Err(Fail::Step(
                "srv held a message other than the ask made after the restore".to_owned(),
            ));
        }
        if let Some(Some(handle)) = &self.cut_ask {
            let found = receipt(&self.responder.seen(), HQ, SRV, handle);
            self.ledger.ask(handle, found);
            if found.admitted || found.answered {
                return Err(Fail::Step(
                    "the ask made while the relay was cut reached srv".to_owned(),
                ));
            }
        }
        Ok(())
    }

    fn alias(&self, actor: &str) -> Result<String, Fail> {
        self.run
            .endpoint_id(actor)
            .map(alias_of)
            .ok_or_else(|| Fail::Step(format!("{actor} has no identity in this run")))
    }

    /// Run one `rustain` command for a side and keep what it printed with that side.
    async fn cli_to_side(&mut self, side: Side, args: &[&str]) -> Done {
        let printed = self.cli(side.as_str(), args).await?;
        let entry = self.outputs.entry(side.as_str().to_owned()).or_default();
        entry.push('\n');
        entry.push_str(&printable(&printed));
        Ok(())
    }

    /// One `rustain` command as `actor`: its own environment and workspace, no terminal,
    /// bounded in time. Returns what it printed.
    async fn cli(&mut self, actor: &str, args: &[&str]) -> Result<String, Fail> {
        let home = self
            .run
            .actor(actor)
            .ok_or_else(|| Fail::Step(format!("{actor} is not part of this run")))?
            .home()
            .clone();
        let provider = provider_environment(self.run_provider(actor).as_ref());
        let mut command = tokio::process::Command::new(&self.binary);
        command
            .env_clear()
            .envs(home.environment())
            .envs(provider)
            .current_dir(&home.workspace)
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(COMMAND_BOUND, command.output())
            .await
            .map_err(|_| Fail::Step(format!("`rustain {}` did not end in time", args.join(" "))))?
            .map_err(|error| Fail::Step(format!("`rustain {}` could not run: {error}", args[0])))?;
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push('\n');
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Ok(text)
    }
}

/// Where the runner looks for the executable of this very process.
///
/// # Errors
/// The path of the running executable is not known.
pub fn own_binary() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|error| format!("the running executable is unknown: {error}"))
}

/// The size of the executable at `path`, in bytes, for the size line.
#[must_use]
pub fn binary_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|meta| meta.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::try_pack::model::ALLOWED_KEYS;

    #[test]
    fn every_key_a_scene_may_press_has_its_bytes_and_nothing_else_does() {
        for key in ALLOWED_KEYS {
            assert!(key_bytes(key).is_some(), "{key}");
        }
        assert_eq!(key_bytes("ctrl_x_enter"), Some(&b"\x18\r"[..]));
        assert_eq!(key_bytes("y"), None, "a letter can never answer a decision");
        // `esc` closes a frame or sets a card aside for later; it decides nothing.
        assert_eq!(key_bytes("esc"), Some(&b"\x1b"[..]));
        assert_eq!(key_bytes("d"), None);
    }

    #[test]
    fn a_choice_is_the_answer_the_card_takes_and_no_other() {
        assert_eq!(answer_of(Choice::Confirm), Answer::Yes);
        assert_eq!(answer_of(Choice::AllowOnce), Answer::Yes);
        assert_eq!(answer_of(Choice::Deny), Answer::No);
        assert_eq!(answer_of(Choice::AlwaysAllow), Answer::Always);
    }

    #[test]
    fn a_peer_id_and_an_alias_are_what_the_product_derives_from_an_endpoint_key() {
        let key = "ab".repeat(32);
        let peer = peer_id(&key).expect("a peer id");
        assert!(peer.starts_with("1220") && peer.len() == 4 + 64);
        assert_eq!(alias_of(&key), "agent-abababab");
        assert!(peer_id("not hex").is_none());
    }

    #[test]
    fn a_profile_names_every_other_actor_by_its_peer_id_and_never_itself() {
        let ids = vec![
            ("hq".to_owned(), "01".repeat(32)),
            ("srv".to_owned(), "02".repeat(32)),
        ];
        let files = profile_files("hq", &ids);
        let profile = &files[0].1;
        assert!(profile.contains(&peer_id(&ids[1].1).expect("id")));
        assert!(!profile.contains(&peer_id(&ids[0].1).expect("id")));
        assert!(profile.contains("accept = \"allow\"") && profile.contains("agent_sends = true"));
        assert_eq!(files[1].0, PathBuf::from("config.toml"));
        // A third actor is one more rule, not a special case.
        let three = [ids, vec![("test".to_owned(), "03".repeat(32))]].concat();
        assert_eq!(
            profile_files("hq", &three)[0]
                .1
                .matches("accept = ")
                .count(),
            2
        );
    }

    #[test]
    fn a_link_wrapped_over_rows_is_joined_and_a_screen_without_one_has_none() {
        let token = format!("rustain-pair-v1.{}", "x".repeat(200));
        let first = &token[..130 - 4];
        let rest = &token[first.len()..];
        let screen = format!("Link:\n    {first}\n{rest}\nmore text\n");
        assert_eq!(link_on_screen(&screen, 130), Some(token.clone()));
        let short = format!("    {}   works once\nafter", &token[..40]);
        assert_eq!(link_on_screen(&short, 130), Some(token[..40].to_owned()));
        assert_eq!(link_on_screen("nothing to see here", 130), None);
    }

    #[test]
    fn a_guest_link_is_read_only_from_the_doors_own_rows_and_only_whole_and_of_that_host() {
        let peer = "ab".repeat(34);
        let link = format!(
            "rustain://watch/v1.{peer}.{}.{}",
            "A".repeat(22),
            "b_-".repeat(14) + "c"
        );
        let framed = |text: &str| -> String {
            text.as_bytes()
                .chunks(50)
                .map(|row| format!("│ log │ {:<50} │\n", std::str::from_utf8(row).unwrap()))
                .collect()
        };
        let door = |role: &str, body: &str| {
            format!(
                "Share\n│ log │ New {role} link for agent-1. It is shown once and forgotten when \
                 this frame closes: │\n{body}│ log │ The holder reads this session. │\n"
            )
        };
        let screen = door("view", &framed(&link));
        assert_eq!(
            guest_link_on_screen(&screen, &peer, "view").as_deref(),
            Some(link.as_str())
        );
        // The wrong role, another host's link, a cut link, and the same text outside the door's
        // own rows (the transcript, a frame with no notice) are not it.
        assert_eq!(guest_link_on_screen(&screen, &peer, "control"), None);
        assert_eq!(
            guest_link_on_screen(&screen, &"cd".repeat(34), "view"),
            None
        );
        let cut = format!(
            "│ log │ New view link for agent-1. It is shown once and forgotten when this frame \
             closes: │\n{}",
            framed(&link[..link.len() - 1])
        );
        assert_eq!(guest_link_on_screen(&cut, &peer, "view"), None);
        assert_eq!(guest_link_on_screen(&framed(&link), &peer, "view"), None);
        assert_eq!(guest_link_on_screen(&link, &peer, "view"), None);
        let early = format!("{}{}", framed(&link), door("view", ""));
        assert_eq!(guest_link_on_screen(&early, &peer, "view"), None);
        // A link whose parts hold a character no link has is refused.
        let bad = link.replace("AAAA", "AA A");
        assert_eq!(
            guest_link_on_screen(&door("view", &framed(&bad)), &peer, "view"),
            None
        );
    }

    #[test]
    fn typed_text_is_refused_while_a_card_is_in_front_and_allowed_otherwise() {
        use crate::adapters::run_port::{Answer, Decision, PortState};
        let mut state = PortState {
            incarnation: "i".into(),
            lease: 1,
            decision: None,
            queued: 1,
            released: false,
        };
        assert_eq!(
            text_allowed(&state),
            Ok(()),
            "a queued card is not in front"
        );
        state.decision = Some(Decision {
            kind: "permission".into(),
            id: "c".into(),
            digest: "d".into(),
            armed: true,
            answers: vec![Answer::Yes, Answer::No],
            typing: false,
            words: None,
        });
        assert_eq!(text_allowed(&state), Err("permission".to_owned()));
    }

    #[test]
    fn a_pack_with_a_bash_turn_is_refused_before_anything_starts() {
        let catalog = Catalog::embedded().expect("pack");
        let plan = catalog.plan(Selection::Journey).expect("plan");
        assert!(
            refuse_tool_children(&plan).is_ok(),
            "the shipped scenes start no tool child"
        );
        let mut bash = (*plan[2]).clone();
        if let Some(persona) = bash.personas.srv.as_mut() {
            persona.turns[0].content = vec![super::super::model::ContentBlock::ToolUse {
                name: "Bash".to_owned(),
                input: serde_json::json!({"command": "true"}),
            }];
        }
        let refused = refuse_tool_children(&[&bash]).expect_err("refused");
        assert!(refused.contains("Bash") && refused.contains("Nothing was started"));
        // Not a list of the tools to refuse, but of the tools to allow: a tool that starts a
        // child under another name is refused too.
        for name in ["Grep", "BashOutput", "Task", "mcp__server__tool"] {
            if let Some(persona) = bash.personas.srv.as_mut() {
                persona.turns[0].content = vec![super::super::model::ContentBlock::ToolUse {
                    name: name.to_owned(),
                    input: serde_json::json!({}),
                }];
            }
            assert!(refuse_tool_children(&[&bash]).is_err(), "{name}");
        }
    }

    #[test]
    fn only_hqs_plain_foreground_task_is_admitted_and_every_other_shape_is_refused() {
        use super::super::model::ContentBlock;
        let catalog = Catalog::embedded().expect("pack");
        let plan = catalog.plan(Selection::Journey).expect("plan");
        let notice = plan
            .iter()
            .position(|scene| scene.id == 4)
            .expect("scene 4 is in the journey");
        let with_task = |actor_hq: bool, input: serde_json::Value| {
            let mut scene = (*plan[notice]).clone();
            let persona = if actor_hq {
                scene.personas.hq.as_mut()
            } else {
                scene.personas.srv.as_mut()
            }
            .expect("persona");
            persona.turns[0].content = vec![ContentBlock::ToolUse {
                name: "task".to_owned(),
                input,
            }];
            refuse_tool_children(&[&scene])
        };
        let plain = serde_json::json!({"description": "d", "prompt": "p"});
        assert!(with_task(true, plain.clone()).is_ok(), "hq's plain task");
        let refused = with_task(false, plain).expect_err("srv has no worker");
        assert!(refused.contains("hq's agent only"), "{refused}");
        for extra in [
            "subagent_type",
            "task_id",
            "tier_hint",
            "model",
            "backend",
            "resume",
            "background",
            "tasks",
            "isolation",
            "worktree",
        ] {
            let mut input = serde_json::json!({"description": "d", "prompt": "p"});
            input[extra] = serde_json::json!("x");
            let refused = with_task(true, input).expect_err(extra);
            assert!(
                refused.contains(extra) && refused.contains("Nothing was started"),
                "{extra}: {refused}"
            );
        }
        for input in [
            serde_json::json!({"description": "d"}),
            serde_json::json!({"prompt": "p"}),
            serde_json::json!({"description": "", "prompt": "p"}),
            serde_json::json!({"description": 1, "prompt": "p"}),
            serde_json::json!("task"),
        ] {
            assert!(with_task(true, input.clone()).is_err(), "{input}");
        }
    }

    #[test]
    fn an_overlap_needs_every_text_on_the_one_frame_and_no_decision_in_front() {
        let wanted = vec!["Needs you (1)".to_owned(), "Agents 1/1".to_owned()];
        let frame = "Asks you: x · Agents 1/1 Log Needs you (1) ^X j";
        assert!(overlap_shows(frame, &wanted, true));
        // One of the two is missing from the frame (two looks at disjoint events).
        assert!(!overlap_shows("Needs you (1)", &wanted, true));
        assert!(!overlap_shows("Agents 1/1", &wanted, true));
        // A card in front or queued: the count may be the card's, not the ask's.
        assert!(!overlap_shows(frame, &wanted, false));
        // Nothing asked for shows nothing.
        assert!(!overlap_shows(frame, &[], true));
    }

    #[test]
    fn the_actors_profile_narrows_the_worker_to_the_process_free_file_tools() {
        let delegation = |actor: &str| -> toml::Table {
            let files = profile_files(actor, &[]);
            let table: toml::Table = files[0].1.parse().expect("the profile is TOML");
            table["tools"]["config"]["delegation"]
                .as_table()
                .expect("delegation")
                .clone()
        };
        let hq = delegation(HQ);
        let leaf: Vec<&str> = hq["leaf_tools"]
            .as_array()
            .expect("leaf_tools")
            .iter()
            .filter_map(toml::Value::as_str)
            .collect();
        assert_eq!(leaf, WORKER_TOOLS);
        assert!(!hq.contains_key("enabled"));
        for tool in leaf {
            assert!(CHILDLESS_TOOLS.contains(&tool), "{tool} is a file tool");
        }
        // srv never delegates: its daemon offers no `task`.
        let srv = delegation(SRV);
        assert_eq!(srv["enabled"].as_bool(), Some(false));
        assert!(!srv.contains_key("leaf_tools"));
    }

    #[test]
    fn the_relay_log_keeps_the_newest_lines_and_a_scene_reads_only_what_names_its_stranger() {
        let mut log = RelayLog::default();
        let stranger = "1220aaaa".to_owned();
        // Lines of an actor that was always there fill the log and are never the stranger's.
        for n in 0..(MAX_RELAY_LINES + 40) {
            log.push(format!("relay admission refused: 1220bbbb{n} (empty)"));
        }
        assert_eq!(log.lines.len(), MAX_RELAY_LINES, "bounded");
        assert!(
            log.lines
                .back()
                .is_some_and(|line| line.contains("1220bbbb295")),
            "the newest line is the one kept"
        );
        let mark = log.mark();
        let names = [stranger.clone()];
        assert_eq!(
            relay_text(&log, mark, &names),
            "",
            "nothing after the mark yet"
        );
        assert_eq!(
            relay_text(&log, 0, &names),
            "",
            "an actor's refusal is not the stranger's"
        );
        log.push(format!("relay admission refused: {stranger} (empty)"));
        assert_eq!(
            relay_text(&log, mark, &names),
            format!("relay admission refused: {stranger} (empty)")
        );
        // The same line before the mark does not count for a scene that began after it.
        let later = log.mark();
        assert_eq!(relay_text(&log, later, &names), "");
        // The bound can drop lines at the front without moving what a mark means.
        for n in 0..MAX_RELAY_LINES {
            log.push(format!("relay admission refused: 1220cccc{n} (empty)"));
        }
        assert_eq!(relay_text(&log, later, &names), "");
        assert_eq!(log.since(later).count(), MAX_RELAY_LINES);
    }

    #[tokio::test]
    async fn a_failed_step_stops_the_provider_before_the_teardown() {
        use super::super::provider::ActorScript;
        let responder = Responder::start(
            "t",
            vec![ActorScript {
                actor: "hq".to_owned(),
                turns: Vec::new(),
            }],
        )
        .await
        .expect("a responder");
        assert!(responder.stopped().is_none());
        end_provider(&responder, "step 4 of 9: it did not happen\nin time");
        let stop = responder.stopped().expect("stopped");
        assert!(matches!(stop.cause, StopCause::Ended { .. }), "{stop}");
        responder.shutdown().await;
    }

    #[tokio::test]
    async fn an_unknown_scene_is_refused_before_anything_is_started() {
        let refused = replay(ReplayOptions {
            binary: PathBuf::from("/nonexistent/rustain"),
            selection: Selection::Scene(15),
            runtime_root: Some(PathBuf::from("/nonexistent/root")),
            watch_bound: Duration::from_secs(1),
            cut: false,
            deny: None,
            stall: None,
        })
        .await
        .expect_err("scene 15 is not in the pack");
        assert_eq!(refused, "scene 15 is not in the pack. Nothing was started.");
    }
}
