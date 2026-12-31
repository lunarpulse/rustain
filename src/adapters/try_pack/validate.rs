//! Semantic validation of one parsed scene (ADR-26-7-01, "Validation deliverables").
//!
//! [`super::model`] is the closed structural schema. This layer adds what a
//! schema cannot prove: ranges, literal-string hygiene, and the binding table.
//! Bindings are local to one scene: an `as` defines a unique name for a typed
//! live source, a `ref` must name an *earlier* step's binding of the right type,
//! owner and use count, and nothing carries over from a prerequisite scene.
//!
//! The validator never touches the network, a process or a file.

use std::collections::HashMap;

use serde_json::Value;

use super::model::{
    ALLOWED_KEYS, Actor, Await, Choice, ContentBlock, Input, MAX_SCENE_ID, MAX_TIMEOUT_MS, Operand,
    Operation, Persona, Playbook, ROOM_ACTORS, ROOM_KEYS, RoomActor, RoomAwait, RoomChoice,
    RoomInput, RoomOperation, RoomScene, RoomSide, RoomTransfer, Scene, SceneCommand, Side,
    StopReason, Transfer,
};
use super::provider::CONVERSATION_TOOL;

const MAX_STEPS: usize = 64;
/// The room pack's scenes are longer: they are whole journeys of several operators.
const MAX_ROOM_STEPS: usize = 128;
const MAX_TURNS: usize = 32;
const MAX_TEXT_BYTES: usize = 4096;
const MAX_PLAYBOOK_BYTES: usize = 600;
const MAX_IDENT_LEN: usize = 32;
const MAX_TOOL_NAME_LEN: usize = 64;
const TEMPLATE_MARKERS: [&str; 3] = ["{{", "{%", "${"];
/// The two instances of the control-centre pack, which may talk to one another.
const CONTROL_CENTRE_ACTORS: [&str; 2] = ["hq", "srv"];
/// The one delegation tool a pack may script: a foreground worker started by hq's writer.
pub const TASK_TOOL: &str = "task";
/// The only keys of a scripted `task` call. Anything else a `task` can carry (a named agent, a
/// model or backend, a resumed, background, batched or isolated task) is refused.
const TASK_KEYS: [&str; 2] = ["description", "prompt"];

/// Why a scripted `task` call is not the one operation a pack may use, or `None` when it is:
/// the generic foreground worker, called by hq, with exactly a literal `description` and
/// `prompt` and nothing else. The same rule is applied when a scene is validated, when a
/// replay is preflighted over every selected scene, and (independently of both) by the daemon
/// when the call is dispatched.
#[must_use]
pub fn task_call_refusal(actor: &str, input: &Value) -> Option<String> {
    if actor != "hq" {
        return Some(format!(
            "`{TASK_TOOL}` is called by hq's agent only, not by {actor}"
        ));
    }
    let Some(map) = input.as_object() else {
        return Some(format!("`{TASK_TOOL}` input must be an object"));
    };
    if let Some(extra) = map.keys().find(|key| !TASK_KEYS.contains(&key.as_str())) {
        return Some(format!(
            "`{TASK_TOOL}` takes only {}; `{}` is refused",
            TASK_KEYS.join(" and "),
            extra.escape_debug()
        ));
    }
    for key in TASK_KEYS {
        match map.get(key).and_then(Value::as_str) {
            Some(text) if !text.trim().is_empty() => {}
            _ => {
                return Some(format!(
                    "`{TASK_TOOL}` needs `{key}` as a literal, non-empty string"
                ));
            }
        }
    }
    None
}

/// Who a persona speaks as and who it may name in a conversation tool call (RR-267-2).
#[derive(Clone, Copy)]
struct Speaker<'a> {
    actor: &'a str,
    actors: &'a [&'a str],
}

/// One thing wrong with a scene: where, and what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub at: String,
    pub message: String,
}

impl Issue {
    fn new(at: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            at: at.into(),
            message: message.into(),
        }
    }
}

/// What a binding holds. The type decides which later operation may consume it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindingKind {
    PairDecision,
    PermissionDecision,
    ConsentDecision,
    PairLink,
    ViewLink,
    ControlLink,
    Ask,
    Fact,
    RoomInvite,
    RoomsSwitch,
}

impl BindingKind {
    const fn label(self) -> &'static str {
        match self {
            Self::PairDecision => "pair_decision",
            Self::PermissionDecision => "permission_decision",
            Self::ConsentDecision => "consent_decision",
            Self::PairLink => "pair_link",
            Self::ViewLink => "view_link",
            Self::ControlLink => "control_link",
            Self::Ask => "ask",
            Self::Fact => "fact",
            Self::RoomInvite => "room_invite_decision",
            Self::RoomsSwitch => "rooms_switch_decision",
        }
    }

    const fn is_link(self) -> bool {
        matches!(self, Self::PairLink | Self::ViewLink | Self::ControlLink)
    }

    const fn is_decision(self) -> bool {
        matches!(
            self,
            Self::PairDecision
                | Self::PermissionDecision
                | Self::ConsentDecision
                | Self::RoomInvite
                | Self::RoomsSwitch
        )
    }
}

struct Binding<A> {
    kind: BindingKind,
    owner: A,
    /// A decision is decided once and a link is moved once; both are then spent.
    spent: bool,
}

/// Validate one scene. An empty result means the scene is valid on its own;
/// pack-level rules (duplicates, prerequisites that exist) are the catalog's.
#[must_use]
pub fn validate_scene(scene: &Scene) -> Vec<Issue> {
    let mut issues = Vec::new();
    check_header(
        &mut issues,
        scene.id,
        &scene.scene,
        &scene.requires,
        &scene.playbook,
        scene.steps.len(),
        MAX_STEPS,
    );

    let holds = declared_holds(scene);
    let mut bindings: HashMap<&str, Binding<Actor>> = HashMap::new();
    let mut released: Vec<&str> = Vec::new();
    let mut awaited: Vec<&str> = Vec::new();
    for (index, hold) in holds.iter().enumerate() {
        if holds[..index].contains(hold) {
            issues.push(Issue::new(
                "personas",
                format!("`{hold}` holds two turns; one name is one claimed request"),
            ));
        }
    }
    for (index, step) in scene.steps.iter().enumerate() {
        let at = format!("steps[{index}]");
        if let Operation::Await(Await::Held { reference, .. }) = &step.operation {
            awaited.push(reference);
        }
        if let Operation::Await(Await::Overlap { reference, .. }) = &step.operation {
            if !awaited.contains(&reference.as_str()) {
                issues.push(Issue::new(
                    format!("{at}.await.ref"),
                    format!("an `overlap` of `{reference}` needs an earlier `held` wait for it"),
                ));
            }
            if released.contains(&reference.as_str()) {
                issues.push(Issue::new(
                    format!("{at}.await.ref"),
                    format!("the hold `{reference}` is released once"),
                ));
            }
            released.push(reference);
        }
        check_step(
            &mut issues,
            &at,
            step.side,
            &step.operation,
            &mut bindings,
            &holds,
        );
    }
    for hold in &holds {
        if !released.contains(hold) {
            issues.push(Issue::new(
                "steps",
                format!("the turn held as `{hold}` is never released by an `overlap` step"),
            ));
        }
    }

    for (actor, persona) in scene.personas.present() {
        let base = format!("personas.{}", actor.side().as_str());
        let speaker = Speaker {
            actor: actor.side().as_str(),
            actors: &CONTROL_CENTRE_ACTORS,
        };
        check_persona(&mut issues, &base, persona, &bindings, Some(speaker), true);
    }
    issues
}

/// The names of the turns a scene holds, in order of appearance.
fn declared_holds(scene: &Scene) -> Vec<&str> {
    scene
        .personas
        .present()
        .flat_map(|(_, persona)| persona.turns.iter())
        .filter_map(|turn| turn.hold.as_deref())
        .collect()
}

/// What every scene file has, whatever the version: number, slug, prerequisites, page text
/// and a bounded, non-empty list of steps.
fn check_header(
    issues: &mut Vec<Issue>,
    id: u8,
    slug: &str,
    requires: &[u8],
    playbook: &Playbook,
    steps: usize,
    max_steps: usize,
) {
    if id > MAX_SCENE_ID {
        issues.push(Issue::new(
            "id",
            format!("scene number {id} is above {MAX_SCENE_ID}"),
        ));
    }
    check_slug(issues, slug);
    check_requires(issues, id, requires);
    check_playbook(issues, playbook);

    if steps == 0 {
        issues.push(Issue::new("steps", "a scene needs at least one step"));
    }
    if steps > max_steps {
        issues.push(Issue::new(
            "steps",
            format!("{steps} steps; at most {max_steps}"),
        ));
    }
}

fn check_slug(issues: &mut Vec<Issue>, slug: &str) {
    if !is_slug(slug) {
        issues.push(Issue::new(
            "scene",
            format!("`{slug}` is not a slug: lowercase letters and digits in groups joined by `-`, at most 40 characters"),
        ));
    }
}

/// A file-name slug: `[a-z0-9]+(-[a-z0-9]+)*`, at most 40 bytes.
#[must_use]
pub fn is_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 40
        && slug.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn check_requires(issues: &mut Vec<Issue>, id: u8, requires: &[u8]) {
    let mut seen = Vec::new();
    for (index, required) in requires.iter().enumerate() {
        let at = format!("requires[{index}]");
        if *required >= id {
            issues.push(Issue::new(
                at,
                format!("scene {id} requires scene {required}, which is not an earlier scene"),
            ));
        } else if seen.contains(required) {
            issues.push(Issue::new(at, format!("scene {required} is listed twice")));
        }
        seen.push(*required);
    }
}

fn check_playbook(issues: &mut Vec<Issue>, playbook: &Playbook) {
    for (name, text) in [
        ("playbook.type", &playbook.instruction),
        ("playbook.expect", &playbook.expect),
        ("playbook.proves", &playbook.proves),
    ] {
        check_text(issues, name, text, MAX_PLAYBOOK_BYTES);
    }
}

/// Literal UTF-8 only: non-blank, bounded, no control character (a newline is one),
/// and no template syntax.
///
/// The byte bound is stricter than the schema's `maxLength`, which counts characters.
fn check_text(issues: &mut Vec<Issue>, at: &str, text: &str, max_bytes: usize) {
    if text.trim().is_empty() {
        issues.push(Issue::new(at, "text must not be blank"));
        return;
    }
    check_literal(issues, at, text, max_bytes);
}

/// The hygiene every scene string obeys, whether a value or an object key.
fn check_literal(issues: &mut Vec<Issue>, at: &str, text: &str, max_bytes: usize) {
    if text.len() > max_bytes {
        issues.push(Issue::new(
            at,
            format!("text is {} bytes; at most {max_bytes}", text.len()),
        ));
    }
    if text.chars().any(char::is_control) {
        issues.push(Issue::new(at, "text contains a control character"));
    }
    if let Some(marker) = TEMPLATE_MARKERS.iter().find(|m| text.contains(**m)) {
        issues.push(Issue::new(
            at,
            format!("text contains template syntax `{marker}`; strings are literal"),
        ));
    }
}

/// An ASCII identifier: a letter, then letters, digits or `_`, at most `max` bytes.
fn is_identifier(name: &str, max: usize) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && name.len() <= max
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn check_timeout(issues: &mut Vec<Issue>, at: &str, timeout_ms: u64) {
    if timeout_ms == 0 || timeout_ms > MAX_TIMEOUT_MS {
        issues.push(Issue::new(
            format!("{at}.timeout_ms"),
            format!("{timeout_ms} ms is outside 1..={MAX_TIMEOUT_MS}"),
        ));
    }
}

fn typed_actor(issues: &mut Vec<Issue>, at: &str, side: Side, what: &str) -> Option<Actor> {
    match side {
        Side::Hq => Some(Actor::Hq),
        Side::Srv => Some(Actor::Srv),
        Side::Relay | Side::Stranger => {
            issues.push(Issue::new(
                at,
                format!(
                    "{what} is state of hq or srv; side `{}` has none",
                    side.as_str()
                ),
            ));
            None
        }
    }
}

fn check_step<'a>(
    issues: &mut Vec<Issue>,
    at: &str,
    side: Side,
    operation: &'a Operation,
    bindings: &mut HashMap<&'a str, Binding<Actor>>,
    holds: &[&str],
) {
    match operation {
        Operation::Await(await_) => check_await(issues, at, side, await_, bindings, holds),
        Operation::Input(input) => check_input(issues, at, side, input, bindings),
        Operation::Transfer(transfer) => check_transfer(issues, at, side, transfer, bindings),
        Operation::Command(command) => check_command(issues, at, side, command),
    }
}

/// A command is run for one side and names, at most, the other actor.
fn check_command(issues: &mut Vec<Issue>, at: &str, side: Side, command: &SceneCommand) {
    let at = format!("{at}.command");
    match command {
        SceneCommand::Pair {} => {
            if side != Side::Srv {
                issues.push(Issue::new(
                    &at,
                    format!(
                        "`pair` is run on srv; side `{}` cannot run it",
                        side.as_str()
                    ),
                ));
            }
        }
        SceneCommand::JoinRelay {} => {
            if side != Side::Stranger {
                issues.push(Issue::new(
                    &at,
                    format!(
                        "`join_relay` is run by the stranger; side `{}` cannot run it",
                        side.as_str()
                    ),
                ));
            }
        }
        SceneCommand::PeerRevoke { peer } | SceneCommand::PeerPing { peer } => {
            let what = format!("`{}`", command.kind());
            let Some(actor) = typed_actor(issues, &at, side, &what) else {
                return;
            };
            if *peer == actor {
                issues.push(Issue::new(
                    format!("{at}.peer"),
                    format!("{what} names the other actor, not {}", side.as_str()),
                ));
            }
        }
    }
}

fn check_await<'a>(
    issues: &mut Vec<Issue>,
    at: &str,
    side: Side,
    await_: &'a Await,
    bindings: &mut HashMap<&'a str, Binding<Actor>>,
    holds: &[&str],
) {
    check_timeout(issues, at, await_.timeout_ms());
    let at = format!("{at}.await");
    let (binding, kind) = match await_ {
        Await::Visible { text, .. } => {
            check_text(issues, &format!("{at}.text"), text, MAX_TEXT_BYTES);
            return;
        }
        Await::Held { reference, .. } | Await::Overlap { reference, .. } => {
            if !holds.contains(&reference.as_str()) {
                issues.push(Issue::new(
                    format!("{at}.ref"),
                    format!("`{reference}` is not the `hold` of a model turn of this scene"),
                ));
            }
            if let Await::Overlap { texts, .. } = await_ {
                if texts.len() < 2 {
                    issues.push(Issue::new(
                        format!("{at}.texts"),
                        "an overlap shows at least two things on one screen",
                    ));
                }
                let squeezed: Vec<String> = texts
                    .iter()
                    .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
                    .collect();
                for (index, text) in squeezed.iter().enumerate() {
                    let other = squeezed
                        .iter()
                        .enumerate()
                        .any(|(at, other)| at != index && (other.contains(text.as_str())));
                    if other {
                        issues.push(Issue::new(
                            format!("{at}.texts[{index}]"),
                            "each text of an overlap is a different thing: none repeats or lies inside another",
                        ));
                    }
                }
                for (index, text) in texts.iter().enumerate() {
                    check_text(
                        issues,
                        &format!("{at}.texts[{index}]"),
                        text,
                        MAX_TEXT_BYTES,
                    );
                }
            }
            let needs_hq = matches!(await_, Await::Overlap { .. });
            if !(side == Side::Hq || (!needs_hq && side == Side::Srv)) {
                issues.push(Issue::new(
                    &at,
                    format!(
                        "`{}` cannot {}: only hq's pane is read for an overlap",
                        side.as_str(),
                        if needs_hq {
                            "show an overlap"
                        } else {
                            "hold a turn"
                        }
                    ),
                ));
            }
            return;
        }
        Await::Answered { reference, .. } => {
            let Some(actor) = typed_actor(issues, &at, side, "an answered receipt") else {
                return;
            };
            if let Some(found) = lookup(issues, &at, reference, bindings) {
                if found.kind != BindingKind::Ask {
                    issues.push(Issue::new(
                        format!("{at}.ref"),
                        format!("`{reference}` is a {}, not an ask", found.kind.label()),
                    ));
                } else if found.owner != actor {
                    issues.push(Issue::new(
                        format!("{at}.ref"),
                        format!(
                            "`{reference}` is an ask of {}, not of {}",
                            found.owner.side().as_str(),
                            side.as_str()
                        ),
                    ));
                }
            }
            return;
        }
        Await::PairDecision { binding, .. } => (binding, BindingKind::PairDecision),
        Await::PermissionDecision { binding, .. } => (binding, BindingKind::PermissionDecision),
        Await::ConsentDecision { binding, .. } => (binding, BindingKind::ConsentDecision),
        Await::PairLink { binding, .. } => (binding, BindingKind::PairLink),
        Await::ViewLink { binding, .. } => (binding, BindingKind::ViewLink),
        Await::ControlLink { binding, .. } => (binding, BindingKind::ControlLink),
        Await::Ask { binding, .. } => (binding, BindingKind::Ask),
        Await::Fact { binding, .. } => (binding, BindingKind::Fact),
    };
    let Some(owner) = typed_actor(issues, &at, side, kind.label()) else {
        return;
    };
    if !is_identifier(binding, MAX_IDENT_LEN) {
        issues.push(Issue::new(
            format!("{at}.as"),
            format!("`{binding}` is not an identifier: ASCII letter first, then letters, digits or `_`, at most {MAX_IDENT_LEN}"),
        ));
    } else if bindings.contains_key(binding.as_str()) {
        issues.push(Issue::new(
            format!("{at}.as"),
            format!("`{binding}` is already bound in this scene"),
        ));
    } else {
        bindings.insert(
            binding.as_str(),
            Binding {
                kind,
                owner,
                spent: false,
            },
        );
    }
}

fn check_input<'a>(
    issues: &mut Vec<Issue>,
    at: &str,
    side: Side,
    input: &'a Input,
    bindings: &mut HashMap<&'a str, Binding<Actor>>,
) {
    let at = format!("{at}.input");
    if side == Side::Relay {
        issues.push(Issue::new(
            &at,
            "the relay takes no input; it is only observed",
        ));
        return;
    }
    match input {
        Input::Text { value } => match value {
            Operand::Literal(text) => {
                check_text(issues, &format!("{at}.value"), text, MAX_TEXT_BYTES);
            }
            Operand::Ref(operand) => {
                if let Some(found) = lookup(issues, &at, &operand.reference, bindings)
                    && found.kind != BindingKind::Fact
                {
                    issues.push(Issue::new(
                        format!("{at}.value"),
                        format!(
                            "`{}` is a {}; only a public fact may be typed",
                            operand.reference,
                            found.kind.label()
                        ),
                    ));
                }
            }
        },
        Input::Key { value } => {
            if !ALLOWED_KEYS.contains(&value.as_str()) {
                issues.push(Issue::new(
                    format!("{at}.value"),
                    format!(
                        "`{value}` is not an allowed key; one of {}",
                        ALLOWED_KEYS.join(", ")
                    ),
                ));
            }
        }
        Input::Decide { reference, choice } => {
            let Some(actor) = typed_actor(issues, &at, side, "a decision") else {
                return;
            };
            let Some(found) = lookup(issues, &at, reference, bindings) else {
                return;
            };
            if !found.kind.is_decision() {
                issues.push(Issue::new(
                    format!("{at}.ref"),
                    format!("`{reference}` is a {}, not a decision", found.kind.label()),
                ));
                return;
            }
            if found.owner != actor {
                issues.push(Issue::new(
                    format!("{at}.ref"),
                    format!(
                        "`{reference}` is a decision of {}; {} cannot decide it",
                        found.owner.side().as_str(),
                        side.as_str()
                    ),
                ));
            }
            let fits = match found.kind {
                BindingKind::PairDecision => matches!(choice, Choice::Confirm | Choice::Deny),
                BindingKind::ConsentDecision => {
                    matches!(choice, Choice::AlwaysAllow | Choice::Deny)
                }
                _ => matches!(choice, Choice::AllowOnce | Choice::Deny),
            };
            if !fits {
                issues.push(Issue::new(
                    format!("{at}.choice"),
                    format!(
                        "`{}` does not answer a {}",
                        choice.as_str(),
                        found.kind.label()
                    ),
                ));
            }
            spend(issues, &at, reference, found);
        }
    }
}

fn check_transfer(
    issues: &mut Vec<Issue>,
    at: &str,
    side: Side,
    transfer: &Transfer,
    bindings: &mut HashMap<&str, Binding<Actor>>,
) {
    let at = format!("{at}.transfer");
    let Some(actor) = typed_actor(issues, &at, side, "a link") else {
        return;
    };
    let Some(found) = lookup(issues, &at, &transfer.reference, bindings) else {
        return;
    };
    if !found.kind.is_link() {
        issues.push(Issue::new(
            format!("{at}.ref"),
            format!(
                "`{}` is a {}, not a link",
                transfer.reference,
                found.kind.label()
            ),
        ));
        return;
    }
    if found.owner != actor {
        issues.push(Issue::new(
            format!("{at}.ref"),
            format!(
                "`{}` is a link issued by {}; {} cannot hand it over",
                transfer.reference,
                found.owner.side().as_str(),
                side.as_str()
            ),
        ));
    }
    if transfer.to == actor {
        issues.push(Issue::new(
            format!("{at}.to"),
            "a link moves to the other actor, not back to its own",
        ));
    }
    spend(issues, &at, &transfer.reference, found);
}

fn lookup<'b, A>(
    issues: &mut Vec<Issue>,
    at: &str,
    name: &str,
    bindings: &'b mut HashMap<&str, Binding<A>>,
) -> Option<&'b mut Binding<A>> {
    let found = bindings.get_mut(name);
    if found.is_none() {
        issues.push(Issue::new(
            format!("{at}.ref"),
            format!(
                "`{name}` is not bound by an earlier step of this scene (bindings are never shared between scenes)"
            ),
        ));
    }
    found
}

fn spend<A>(issues: &mut Vec<Issue>, at: &str, name: &str, binding: &mut Binding<A>) {
    if binding.spent {
        issues.push(Issue::new(
            format!("{at}.ref"),
            format!("`{name}` was already used; a decision or link is single use"),
        ));
    }
    binding.spent = true;
}

fn check_persona<A>(
    issues: &mut Vec<Issue>,
    base: &str,
    persona: &Persona,
    bindings: &HashMap<&str, Binding<A>>,
    speaker: Option<Speaker<'_>>,
    holds_allowed: bool,
) {
    if persona.turns.is_empty() {
        issues.push(Issue::new(
            format!("{base}.turns"),
            "a persona needs at least one turn; omit it when there is no model work",
        ));
    }
    if persona.turns.len() > MAX_TURNS {
        issues.push(Issue::new(
            format!("{base}.turns"),
            format!("{} turns; at most {MAX_TURNS}", persona.turns.len()),
        ));
    }
    for (index, turn) in persona.turns.iter().enumerate() {
        let at = format!("{base}.turns[{index}]");
        match &turn.expect {
            Operand::Literal(text) => {
                check_text(issues, &format!("{at}.expect"), text, MAX_TEXT_BYTES);
            }
            Operand::Ref(operand) => match bindings.get(operand.reference.as_str()) {
                None => issues.push(Issue::new(
                    format!("{at}.expect"),
                    format!("`{}` is not bound in this scene", operand.reference),
                )),
                Some(found) if found.kind != BindingKind::Fact => issues.push(Issue::new(
                    format!("{at}.expect"),
                    format!(
                        "`{}` is an opaque {}; a model turn may only match a public fact",
                        operand.reference,
                        found.kind.label()
                    ),
                )),
                Some(_) => {}
            },
        }
        if let Some(hold) = &turn.hold {
            if !holds_allowed {
                issues.push(Issue::new(
                    format!("{at}.hold"),
                    "this pack holds no model turn",
                ));
            } else if !is_identifier(hold, MAX_IDENT_LEN) {
                issues.push(Issue::new(
                    format!("{at}.hold"),
                    format!("`{hold}` is not an identifier: ASCII letter first, then letters, digits or `_`, at most {MAX_IDENT_LEN}"),
                ));
            }
        }
        check_content(issues, &at, turn.stop_reason, &turn.content, speaker);
    }
}

fn check_content(
    issues: &mut Vec<Issue>,
    at: &str,
    stop_reason: StopReason,
    content: &[ContentBlock],
    speaker: Option<Speaker<'_>>,
) {
    if content.is_empty() {
        issues.push(Issue::new(format!("{at}.content"), "a turn needs content"));
    }
    let mut tool_uses = 0;
    for (index, block) in content.iter().enumerate() {
        let at = format!("{at}.content[{index}]");
        match block {
            ContentBlock::Text { text } => {
                check_text(issues, &format!("{at}.text"), text, MAX_TEXT_BYTES);
            }
            ContentBlock::ToolUse { name, input } => {
                tool_uses += 1;
                if !is_identifier(name, MAX_TOOL_NAME_LEN) {
                    issues.push(Issue::new(
                        format!("{at}.name"),
                        format!("`{name}` is not a tool name"),
                    ));
                }
                if !input.is_object() {
                    issues.push(Issue::new(
                        format!("{at}.input"),
                        "tool input must be an object",
                    ));
                }
                check_json_literal(issues, &format!("{at}.input"), input);
                if let Some(speaker) = speaker
                    && name == CONVERSATION_TOOL
                {
                    check_conversation_input(issues, &format!("{at}.input"), input, speaker);
                }
                if name == TASK_TOOL
                    && let Some(why) = task_call_refusal(speaker.map_or("", |s| s.actor), input)
                {
                    issues.push(Issue::new(format!("{at}.input"), why));
                }
            }
        }
    }
    let wants_tool = stop_reason == StopReason::ToolUse;
    if wants_tool && tool_uses == 0 {
        issues.push(Issue::new(
            format!("{at}.stop_reason"),
            "stop_reason tool_use needs a tool_use block",
        ));
    }
    if !wants_tool && tool_uses > 0 {
        issues.push(Issue::new(
            format!("{at}.stop_reason"),
            format!(
                "a tool_use block needs stop_reason tool_use, not {}",
                stop_reason.as_str()
            ),
        ));
    }
}

/// A `converse_with_peer` call in a scene (RR-267-2, RR-267-3). `peer` names an actor other
/// than the speaker, never an alias: the responder swaps in the alias the pairing gave. A
/// reply never carries its handle: the responder reads it from the one open ask.
fn check_conversation_input(
    issues: &mut Vec<Issue>,
    at: &str,
    input: &Value,
    speaker: Speaker<'_>,
) {
    let Some(map) = input.as_object() else {
        return;
    };
    match map.get("peer").and_then(Value::as_str) {
        Some(peer) if peer != speaker.actor && speaker.actors.contains(&peer) => {}
        _ => issues.push(Issue::new(
            format!("{at}.peer"),
            format!(
                "`peer` names an actor other than {}: one of {}",
                speaker.actor,
                speaker.actors.join(", ")
            ),
        )),
    }
    if map.contains_key("reply_to") {
        issues.push(Issue::new(
            format!("{at}.reply_to"),
            "`reply_to` is filled in by the replay from the one open ask; a scene never writes it",
        ));
    }
    if map.get("intent").and_then(Value::as_str) == Some("reply") && map.contains_key("thread") {
        issues.push(Issue::new(
            format!("{at}.thread"),
            "a reply stays in its ask's thread; omit `thread`",
        ));
    }
}

/// Model content is literal. Strings, and the keys of objects, obey the text rules
/// (a blank string is data here, as in any tool argument), and an object that is
/// nothing but `{"ref": "..."}` is a substitution, which only a whole `value` or
/// `expect` may carry.
fn check_json_literal(issues: &mut Vec<Issue>, at: &str, value: &Value) {
    match value {
        Value::String(text) => check_literal(issues, at, text, MAX_TEXT_BYTES),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                check_json_literal(issues, &format!("{at}[{index}]"), item);
            }
        }
        Value::Object(map) => {
            if map.len() == 1 && map.get("ref").is_some_and(Value::is_string) {
                issues.push(Issue::new(
                    at,
                    "a reference is not allowed inside model content; only a turn's `expect` may name a fact",
                ));
            }
            for (key, item) in map {
                let member = format!("{at}.{}", key.escape_debug());
                check_literal(issues, &format!("{member} (key)"), key, MAX_TEXT_BYTES);
                check_json_literal(issues, &member, item);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

// ---------------------------------------------------------------------------
// Version 2: the room pack. Same rules, same binding table, with the room's four
// actors and its own decision types. Bindings are still local to one scene.
// ---------------------------------------------------------------------------

/// Validate one room scene. An empty result means the scene is valid on its own;
/// pack-level rules are the room catalog's.
#[must_use]
pub fn validate_room_scene(scene: &RoomScene) -> Vec<Issue> {
    let mut issues = Vec::new();
    check_header(
        &mut issues,
        scene.id,
        &scene.scene,
        &scene.requires,
        &scene.playbook,
        scene.steps.len(),
        MAX_ROOM_STEPS,
    );

    let mut bindings: HashMap<&str, Binding<RoomActor>> = HashMap::new();
    for (index, step) in scene.steps.iter().enumerate() {
        let at = format!("steps[{index}]");
        match &step.operation {
            RoomOperation::Await(await_) => {
                check_room_await(&mut issues, &at, step.side, await_, &mut bindings);
            }
            RoomOperation::Input(input) => {
                check_room_input(&mut issues, &at, step.side, input, &mut bindings);
            }
            RoomOperation::Transfer(transfer) => {
                check_room_transfer(&mut issues, &at, step.side, transfer, &mut bindings);
            }
        }
    }

    for (actor, persona) in scene.personas.present() {
        let base = format!("personas.{}", actor.as_str());
        let speaker = Speaker {
            actor: actor.as_str(),
            actors: &ROOM_ACTORS,
        };
        check_persona(&mut issues, &base, persona, &bindings, Some(speaker), false);
    }
    issues
}

fn typed_room_actor(
    issues: &mut Vec<Issue>,
    at: &str,
    side: RoomSide,
    what: &str,
) -> Option<RoomActor> {
    let actor = side.actor();
    if actor.is_none() {
        issues.push(Issue::new(
            at,
            format!(
                "{what} is state of {}; side `{}` has none",
                ROOM_ACTORS.join(", "),
                side.as_str()
            ),
        ));
    }
    actor
}

fn check_room_await<'a>(
    issues: &mut Vec<Issue>,
    at: &str,
    side: RoomSide,
    await_: &'a RoomAwait,
    bindings: &mut HashMap<&'a str, Binding<RoomActor>>,
) {
    check_timeout(issues, at, await_.timeout_ms());
    let at = format!("{at}.await");
    let (binding, kind) = match await_ {
        RoomAwait::Visible { text, .. } => {
            check_text(issues, &format!("{at}.text"), text, MAX_TEXT_BYTES);
            return;
        }
        RoomAwait::Answered { reference, .. } => {
            let Some(actor) = typed_room_actor(issues, &at, side, "an answered receipt") else {
                return;
            };
            if let Some(found) = lookup(issues, &at, reference, bindings) {
                if found.kind != BindingKind::Ask {
                    issues.push(Issue::new(
                        format!("{at}.ref"),
                        format!("`{reference}` is a {}, not an ask", found.kind.label()),
                    ));
                } else if found.owner != actor {
                    issues.push(Issue::new(
                        format!("{at}.ref"),
                        format!(
                            "`{reference}` is an ask of {}, not of {}",
                            found.owner.as_str(),
                            side.as_str()
                        ),
                    ));
                }
            }
            return;
        }
        RoomAwait::PairDecision { binding, .. } => (binding, BindingKind::PairDecision),
        RoomAwait::PermissionDecision { binding, .. } => (binding, BindingKind::PermissionDecision),
        RoomAwait::PairLink { binding, .. } => (binding, BindingKind::PairLink),
        RoomAwait::Ask { binding, .. } => (binding, BindingKind::Ask),
        RoomAwait::Fact { binding, .. } => (binding, BindingKind::Fact),
        RoomAwait::RoomInviteDecision { binding, .. } => (binding, BindingKind::RoomInvite),
        RoomAwait::RoomsSwitchDecision { binding, .. } => (binding, BindingKind::RoomsSwitch),
    };
    let Some(owner) = typed_room_actor(issues, &at, side, kind.label()) else {
        return;
    };
    if !is_identifier(binding, MAX_IDENT_LEN) {
        issues.push(Issue::new(
            format!("{at}.as"),
            format!("`{binding}` is not an identifier: ASCII letter first, then letters, digits or `_`, at most {MAX_IDENT_LEN}"),
        ));
    } else if bindings.contains_key(binding.as_str()) {
        issues.push(Issue::new(
            format!("{at}.as"),
            format!("`{binding}` is already bound in this scene"),
        ));
    } else {
        bindings.insert(
            binding.as_str(),
            Binding {
                kind,
                owner,
                spent: false,
            },
        );
    }
}

fn check_room_input<'a>(
    issues: &mut Vec<Issue>,
    at: &str,
    side: RoomSide,
    input: &'a RoomInput,
    bindings: &mut HashMap<&'a str, Binding<RoomActor>>,
) {
    let at = format!("{at}.input");
    if side == RoomSide::Relay {
        issues.push(Issue::new(
            &at,
            "the relay takes no input; it is only observed",
        ));
        return;
    }
    match input {
        RoomInput::Text { value } => match value {
            Operand::Literal(text) => {
                check_text(issues, &format!("{at}.value"), text, MAX_TEXT_BYTES);
            }
            Operand::Ref(operand) => {
                if let Some(found) = lookup(issues, &at, &operand.reference, bindings)
                    && found.kind != BindingKind::Fact
                {
                    issues.push(Issue::new(
                        format!("{at}.value"),
                        format!(
                            "`{}` is a {}; only a public fact may be typed",
                            operand.reference,
                            found.kind.label()
                        ),
                    ));
                }
            }
        },
        RoomInput::Key { value } => {
            if !ROOM_KEYS.iter().any(|(name, _)| name == value) {
                let names: Vec<&str> = ROOM_KEYS.iter().map(|(name, _)| *name).collect();
                issues.push(Issue::new(
                    format!("{at}.value"),
                    format!(
                        "`{value}` is not an allowed key; one of {}",
                        names.join(", ")
                    ),
                ));
            }
        }
        RoomInput::Decide { reference, choice } => {
            let Some(actor) = typed_room_actor(issues, &at, side, "a decision") else {
                return;
            };
            let Some(found) = lookup(issues, &at, reference, bindings) else {
                return;
            };
            if !found.kind.is_decision() {
                issues.push(Issue::new(
                    format!("{at}.ref"),
                    format!("`{reference}` is a {}, not a decision", found.kind.label()),
                ));
                return;
            }
            if found.owner != actor {
                issues.push(Issue::new(
                    format!("{at}.ref"),
                    format!(
                        "`{reference}` is a decision of {}; {} cannot decide it",
                        found.owner.as_str(),
                        side.as_str()
                    ),
                ));
            }
            let fits = match found.kind {
                BindingKind::PairDecision => {
                    matches!(choice, RoomChoice::Confirm | RoomChoice::Deny)
                }
                BindingKind::PermissionDecision => {
                    matches!(choice, RoomChoice::AllowOnce | RoomChoice::Deny)
                }
                BindingKind::RoomInvite => {
                    matches!(choice, RoomChoice::Accept | RoomChoice::Decline)
                }
                BindingKind::RoomsSwitch => {
                    matches!(choice, RoomChoice::TurnOn | RoomChoice::KeepOff)
                }
                _ => false,
            };
            if !fits {
                issues.push(Issue::new(
                    format!("{at}.choice"),
                    format!(
                        "`{}` does not answer a {}",
                        choice.as_str(),
                        found.kind.label()
                    ),
                ));
            }
            spend(issues, &at, reference, found);
        }
    }
}

fn check_room_transfer(
    issues: &mut Vec<Issue>,
    at: &str,
    side: RoomSide,
    transfer: &RoomTransfer,
    bindings: &mut HashMap<&str, Binding<RoomActor>>,
) {
    let at = format!("{at}.transfer");
    let Some(actor) = typed_room_actor(issues, &at, side, "a link") else {
        return;
    };
    let Some(found) = lookup(issues, &at, &transfer.reference, bindings) else {
        return;
    };
    if !found.kind.is_link() {
        issues.push(Issue::new(
            format!("{at}.ref"),
            format!(
                "`{}` is a {}, not a link",
                transfer.reference,
                found.kind.label()
            ),
        ));
        return;
    }
    if found.owner != actor {
        issues.push(Issue::new(
            format!("{at}.ref"),
            format!(
                "`{}` is a link issued by {}; {} cannot hand it over",
                transfer.reference,
                found.owner.as_str(),
                side.as_str()
            ),
        ));
    }
    if transfer.to == actor {
        issues.push(Issue::new(
            format!("{at}.to"),
            "a link moves to another actor, not back to its own",
        ));
    }
    spend(issues, &at, &transfer.reference, found);
}
