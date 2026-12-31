//! The scene page: what a person reads for one scene (journey companion,
//! "Playbook": what to type, what to expect, what it proves).
//!
//! A page is rendered from the validated scene file alone. It executes nothing, and
//! it carries no link, bearer value or decision: a scene file holds none, and the
//! renderer prints only the fields below.

use std::collections::HashMap;
use std::fmt::Write as _;

use super::catalog::{Catalog, UnknownScene};
use super::model::{
    Actor, ContentBlock, Operand, Operation, ROOM_KEYS, RoomAwait, RoomChoice, RoomInput,
    RoomOperation, RoomScene, RoomStep, Scene, SceneCommand, Side, Turn,
};
use super::room_catalog::RoomCatalog;

impl Catalog {
    /// The page for scene `id`, with the scenes that run before it and its recorded model turns.
    ///
    /// # Errors
    /// The scene is not in the pack.
    pub fn render_page(&self, id: u8) -> Result<String, UnknownScene> {
        let closure = self.closure(id)?;
        let scene = self.get(id).ok_or(UnknownScene(id))?;
        let mut page = String::new();
        let _ = writeln!(page, "Scene {} · {}", scene.id, scene.scene);
        let before: Vec<String> = closure
            .iter()
            .filter(|n| **n != id)
            .filter_map(|n| self.get(*n))
            .map(|s| format!("{} {}", s.id, s.scene))
            .collect();
        if before.is_empty() {
            let _ = writeln!(
                page,
                "Runs first: nothing; this scene starts from a fresh run."
            );
        } else {
            let _ = writeln!(
                page,
                "Runs first, once each, in this order: scene {}.",
                before.join(", scene ")
            );
        }
        section(&mut page, "What to do", &scene.playbook.instruction);
        section(&mut page, "What you should see", &scene.playbook.expect);
        section(&mut page, "What it proves", &scene.playbook.proves);
        render_commands(&mut page, scene);
        render_turns(&mut page, scene);
        Ok(page)
    }
}

impl Catalog {
    /// The page for scene `id` as someone follows it by hand with their own provider: what to
    /// do, what to see, what it proves and the by-hand commands. The recorded replies are a
    /// replay's and are not on it.
    ///
    /// # Errors
    /// The scene is not in the pack.
    pub fn render_live_page(&self, id: u8) -> Result<String, UnknownScene> {
        let scene = self.get(id).ok_or(UnknownScene(id))?;
        let mut page = String::new();
        let _ = writeln!(page, "Scene {} \u{b7} {}", scene.id, scene.scene);
        section(
            &mut page,
            "What to do",
            &live_instruction(&scene.playbook.instruction),
        );
        section(&mut page, "What you should see", &scene.playbook.expect);
        section(&mut page, "What it proves", &scene.playbook.proves);
        render_commands(&mut page, scene);
        if mentions_cards(&scene.playbook.instruction) {
            page.push_str(LIVE_CARDS);
        }
        Ok(page)
    }
}

/// Printed on a live page whose replay instruction names cards. The replay pairs with a plain
/// `y`, so it answers a sender-consent card for each side; a person who answered `t` is raised
/// none for conversation messages, and counts the cards that do come.
const LIVE_CARDS: &str = "\nCards when you paired with `t`\n  \
    Skip any step above that says to allow a sender or a peer message: a `t` is your answer for \
    the peer's conversation messages, so no sender-consent card is raised for them. The tool \
    permission cards still ask, and each answer is one counted `confirmation`: the hq agent's \
    send, and the srv agent's reply. A file the srv agent reads inside its workspace raised no \
    card in the one-host run; if yours does, answer it and count it. A card queued behind a \
    streaming turn is opened with `Ctrl+X q`, then Enter: record that as one `queued` line, \
    which is not counted. If a sender-consent card does appear, you paired with `y` or the `t` \
    was withdrawn: record it and answer it.\n";

/// The replay answers a sender-consent card for each side (it pairs with `y`) and reads its fact
/// file from the replay's fixture. A live page says what a `t` journey asks instead.
fn live_instruction(instruction: &str) -> String {
    instruction.replace(
        "Allow the hq agent to send, allow peer messages from hq on srv, allow srv to read its \
         fact file, and allow the answer from srv on hq.",
        "Allow the hq agent to send, and allow the srv agent's reply when its card appears.",
    )
}

fn mentions_cards(instruction: &str) -> bool {
    instruction.contains("Allow ") || instruction.contains("allow ")
}

/// The by-hand command of each `command` step, in step order (ADR-26-7-01, Amendment 3).
/// A scene with no command step prints nothing here.
fn render_commands(page: &mut String, scene: &Scene) {
    let lines: Vec<String> = scene
        .steps
        .iter()
        .filter_map(|step| match &step.operation {
            Operation::Command(command) => Some(command_line(step.side, command)),
            _ => None,
        })
        .collect();
    if lines.is_empty() {
        return;
    }
    let _ = writeln!(page, "\nBy hand");
    for line in lines {
        let _ = writeln!(page, "  {line}");
    }
}

fn command_line(side: Side, command: &SceneCommand) -> String {
    let side = side.as_str();
    match command {
        SceneCommand::Pair {} => format!(
            "{side}: run `rustain pair`. Where the words are compared, type `t` instead of `y` to \
             say they match and that your agent and the peer may talk: that is your own opt-in, \
             and no profile edit is needed. On hq the same is the `t` key on the words card."
        ),
        SceneCommand::PeerRevoke { peer } => format!(
            "{side}: run `rustain peer revoke <name of {}>`; `rustain peer list` shows the name.",
            peer.side().as_str()
        ),
        SceneCommand::PeerPing { peer } => format!(
            "{side}: run `rustain peer probe <name of {}>`; `rustain peer list` shows the name.",
            peer.side().as_str()
        ),
        SceneCommand::JoinRelay {} => format!(
            "{side}: start a third rustain that names this relay in its own \
             `.rustain/relay.json` and run `rustain pair` there."
        ),
    }
}

fn section(page: &mut String, title: &str, text: &str) {
    let _ = write!(page, "\n{title}\n  {text}\n");
}

fn render_turns(page: &mut String, scene: &Scene) {
    let _ = writeln!(page, "\nRecorded model replies");
    let mut any = false;
    for (actor, persona) in scene.personas.present() {
        any = true;
        let _ = writeln!(page, "  {}", actor_name(actor));
        for (index, turn) in persona.turns.iter().enumerate() {
            render_turn(page, index + 1, turn, &|reference| {
                format!("the value of fact `{reference}`")
            });
        }
    }
    if !any {
        let _ = writeln!(page, "  None: this scene needs no model reply.");
    }
}

/// One scripted model turn. `fact` words a reference to a tool result.
fn render_turn(page: &mut String, number: usize, turn: &Turn, fact: &dyn Fn(&str) -> String) {
    let trigger = match &turn.expect {
        Operand::Literal(text) => format!("\"{text}\""),
        Operand::Ref(operand) => fact(&operand.reference),
    };
    let _ = writeln!(page, "    {number}. When the request has {trigger}:");
    for block in &turn.content {
        match block {
            ContentBlock::Text { text } => {
                for line in text.lines() {
                    let _ = writeln!(page, "         says: {line}");
                }
            }
            ContentBlock::ToolUse { name, input } => {
                let _ = writeln!(page, "         calls {name} {input}");
            }
        }
    }
}

const fn actor_name(actor: Actor) -> &'static str {
    match actor {
        Actor::Hq => "hq (control centre)",
        Actor::Srv => "srv (server)",
    }
}

impl RoomCatalog {
    /// The playbook page for a room run: scene `id` with the scenes it needs first, or every
    /// scene. Each scene lists what to do, what to see, what it proves, every step in
    /// order and its recorded model turns.
    ///
    /// A step that answers an earlier one points at it by step number, so the page never
    /// shows a binding name and never leaves one unresolved.
    ///
    /// # Errors
    /// The selected scene is not in the pack.
    pub fn render_playbook(&self, selection: Option<u8>) -> Result<String, UnknownScene> {
        let plan = self.plan(selection)?;
        let mut page = String::new();
        let numbers: Vec<String> = plan
            .scenes()
            .iter()
            .map(|scene| format!("{} {}", scene.id, scene.scene))
            .collect();
        match plan.selected() {
            None => {
                let _ = writeln!(
                    page,
                    "Room pack playbook: every scene, in order: scene {}.",
                    numbers.join(", scene ")
                );
            }
            Some(id) => {
                let _ = writeln!(
                    page,
                    "Room pack playbook for scene {id}, with the scenes it needs first, in \
                     order: scene {}.",
                    numbers.join(", scene ")
                );
            }
        }
        for scene in plan.scenes() {
            render_room_scene(&mut page, scene);
        }
        Ok(page)
    }
}

fn render_room_scene(page: &mut String, scene: &RoomScene) {
    let _ = writeln!(page, "\nScene {} \u{b7} {}", scene.id, scene.scene);
    if scene.requires.is_empty() {
        let _ = writeln!(
            page,
            "Needs first: nothing; this scene starts from a fresh run."
        );
    } else {
        let needs: Vec<String> = scene.requires.iter().map(u8::to_string).collect();
        let _ = writeln!(page, "Needs first: scene {}.", needs.join(", scene "));
    }
    section(page, "What to do", &scene.playbook.instruction);
    section(page, "What you should see", &scene.playbook.expect);
    section(page, "What it proves", &scene.playbook.proves);

    let mut produced: HashMap<&str, usize> = HashMap::new();
    let _ = writeln!(page, "\nSteps");
    for (index, step) in scene.steps.iter().enumerate() {
        let number = index + 1;
        if let RoomOperation::Await(await_) = &step.operation
            && let Some(name) = bound_name(await_)
        {
            produced.insert(name, number);
        }
        let _ = writeln!(page, "  {number}. {}", describe_step(step, &produced));
    }

    let _ = writeln!(page, "\nRecorded model replies");
    let mut any = false;
    for (actor, persona) in scene.personas.present() {
        any = true;
        let _ = writeln!(page, "  {}", actor.as_str());
        for (index, turn) in persona.turns.iter().enumerate() {
            render_turn(page, index + 1, turn, &|reference| {
                format!("the tool result of {}", from_step(&produced, reference))
            });
        }
    }
    if !any {
        let _ = writeln!(page, "  None: this scene needs no model reply.");
    }
}

/// The name an `await` binds, when it binds one.
fn bound_name(await_: &RoomAwait) -> Option<&str> {
    match await_ {
        RoomAwait::PairDecision { binding, .. }
        | RoomAwait::PermissionDecision { binding, .. }
        | RoomAwait::PairLink { binding, .. }
        | RoomAwait::Ask { binding, .. }
        | RoomAwait::Fact { binding, .. }
        | RoomAwait::RoomInviteDecision { binding, .. }
        | RoomAwait::RoomsSwitchDecision { binding, .. } => Some(binding.as_str()),
        RoomAwait::Visible { .. } | RoomAwait::Answered { .. } => None,
    }
}

/// Where a reference was produced, by step number. Validation made every reference name an
/// earlier step of its own scene, so the fallback is never worded for a shipped scene.
fn from_step(produced: &HashMap<&str, usize>, reference: &str) -> String {
    produced.get(reference).map_or_else(
        || "an earlier step".to_owned(),
        |number| format!("step {number}"),
    )
}

fn describe_step(step: &RoomStep, produced: &HashMap<&str, usize>) -> String {
    let side = step.side.as_str();
    match &step.operation {
        RoomOperation::Await(await_) => {
            let within = format!("(at most {})", wait_words(await_.timeout_ms()));
            let what = match await_ {
                RoomAwait::Visible { text, .. } => format!("until \"{text}\" is on screen"),
                RoomAwait::PairDecision { .. } => "for its pairing decision".to_owned(),
                RoomAwait::PermissionDecision { .. } => {
                    "for its tool-permission decision".to_owned()
                }
                RoomAwait::PairLink { .. } => "for a new pairing link".to_owned(),
                RoomAwait::Ask { .. } => "for the ask it submitted".to_owned(),
                RoomAwait::Fact { .. } => "for a tool result".to_owned(),
                RoomAwait::Answered { reference, .. } => {
                    format!(
                        "for the answer to the ask of {}",
                        from_step(produced, reference)
                    )
                }
                RoomAwait::RoomInviteDecision { .. } => {
                    "for the room invite to appear as a decision".to_owned()
                }
                RoomAwait::RoomsSwitchDecision { .. } => {
                    "for the \"Turn rooms on\" decision".to_owned()
                }
            };
            format!("{side} waits {what} {within}.")
        }
        RoomOperation::Input(RoomInput::Key { value }) => {
            let label = ROOM_KEYS
                .iter()
                .find(|(name, _)| name == value)
                .map_or(value.as_str(), |(_, label)| *label);
            format!("{side} presses {label}.")
        }
        RoomOperation::Input(RoomInput::Text { value }) => match value {
            Operand::Literal(text) => format!("{side} types \"{text}\"."),
            Operand::Ref(operand) => format!(
                "{side} types the tool result of {}.",
                from_step(produced, &operand.reference)
            ),
        },
        RoomOperation::Input(RoomInput::Decide { reference, choice }) => format!(
            "{side} answers the decision of {}: {}.",
            from_step(produced, reference),
            choice_words(*choice)
        ),
        RoomOperation::Transfer(transfer) => format!(
            "{side} hands the pairing link of {} to {}.",
            from_step(produced, &transfer.reference),
            transfer.to.as_str()
        ),
    }
}

const fn choice_words(choice: RoomChoice) -> &'static str {
    match choice {
        RoomChoice::Confirm => "confirm",
        RoomChoice::Deny => "deny",
        RoomChoice::AllowOnce => "allow once",
        RoomChoice::Accept => "accept",
        RoomChoice::Decline => "decline",
        RoomChoice::TurnOn => "turn rooms on",
        RoomChoice::KeepOff => "keep rooms off",
    }
}

fn wait_words(timeout_ms: u64) -> String {
    if timeout_ms.is_multiple_of(1000) {
        format!("{} s", timeout_ms / 1000)
    } else {
        format!("{timeout_ms} ms")
    }
}
