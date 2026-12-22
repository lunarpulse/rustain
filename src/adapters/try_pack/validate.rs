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
    Operation, Persona, Playbook, Scene, Side, StopReason, Transfer,
};

const MAX_STEPS: usize = 64;
const MAX_TURNS: usize = 32;
const MAX_TEXT_BYTES: usize = 4096;
const MAX_PLAYBOOK_BYTES: usize = 600;
const MAX_IDENT_LEN: usize = 32;
const MAX_TOOL_NAME_LEN: usize = 64;
const TEMPLATE_MARKERS: [&str; 3] = ["{{", "{%", "${"];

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
    PairLink,
    ViewLink,
    ControlLink,
    Ask,
    Fact,
}

impl BindingKind {
    const fn label(self) -> &'static str {
        match self {
            Self::PairDecision => "pair_decision",
            Self::PermissionDecision => "permission_decision",
            Self::PairLink => "pair_link",
            Self::ViewLink => "view_link",
            Self::ControlLink => "control_link",
            Self::Ask => "ask",
            Self::Fact => "fact",
        }
    }

    const fn is_link(self) -> bool {
        matches!(self, Self::PairLink | Self::ViewLink | Self::ControlLink)
    }

    const fn is_decision(self) -> bool {
        matches!(self, Self::PairDecision | Self::PermissionDecision)
    }
}

struct Binding {
    kind: BindingKind,
    owner: Actor,
    /// A decision is decided once and a link is moved once; both are then spent.
    spent: bool,
}

/// Validate one scene. An empty result means the scene is valid on its own;
/// pack-level rules (duplicates, prerequisites that exist) are the catalog's.
#[must_use]
pub fn validate_scene(scene: &Scene) -> Vec<Issue> {
    let mut issues = Vec::new();
    if scene.id > MAX_SCENE_ID {
        issues.push(Issue::new(
            "id",
            format!("scene number {} is above {MAX_SCENE_ID}", scene.id),
        ));
    }
    check_slug(&mut issues, &scene.scene);
    check_requires(&mut issues, scene);
    check_playbook(&mut issues, &scene.playbook);

    if scene.steps.is_empty() {
        issues.push(Issue::new("steps", "a scene needs at least one step"));
    }
    if scene.steps.len() > MAX_STEPS {
        issues.push(Issue::new(
            "steps",
            format!("{} steps; at most {MAX_STEPS}", scene.steps.len()),
        ));
    }

    let mut bindings: HashMap<&str, Binding> = HashMap::new();
    for (index, step) in scene.steps.iter().enumerate() {
        let at = format!("steps[{index}]");
        check_step(&mut issues, &at, step.side, &step.operation, &mut bindings);
    }

    for (actor, persona) in scene.personas.present() {
        check_persona(&mut issues, actor, persona, &bindings);
    }
    issues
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

fn check_requires(issues: &mut Vec<Issue>, scene: &Scene) {
    let mut seen = Vec::new();
    for (index, required) in scene.requires.iter().enumerate() {
        let at = format!("requires[{index}]");
        if *required >= scene.id {
            issues.push(Issue::new(
                at,
                format!(
                    "scene {} requires scene {required}, which is not an earlier scene",
                    scene.id
                ),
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
    bindings: &mut HashMap<&'a str, Binding>,
) {
    match operation {
        Operation::Await(await_) => check_await(issues, at, side, await_, bindings),
        Operation::Input(input) => check_input(issues, at, side, input, bindings),
        Operation::Transfer(transfer) => check_transfer(issues, at, side, transfer, bindings),
    }
}

fn check_await<'a>(
    issues: &mut Vec<Issue>,
    at: &str,
    side: Side,
    await_: &'a Await,
    bindings: &mut HashMap<&'a str, Binding>,
) {
    check_timeout(issues, at, await_.timeout_ms());
    let at = format!("{at}.await");
    let (binding, kind) = match await_ {
        Await::Visible { text, .. } => {
            check_text(issues, &format!("{at}.text"), text, MAX_TEXT_BYTES);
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
    bindings: &mut HashMap<&'a str, Binding>,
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
    bindings: &mut HashMap<&str, Binding>,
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

fn lookup<'b>(
    issues: &mut Vec<Issue>,
    at: &str,
    name: &str,
    bindings: &'b mut HashMap<&str, Binding>,
) -> Option<&'b mut Binding> {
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

fn spend(issues: &mut Vec<Issue>, at: &str, name: &str, binding: &mut Binding) {
    if binding.spent {
        issues.push(Issue::new(
            format!("{at}.ref"),
            format!("`{name}` was already used; a decision or link is single use"),
        ));
    }
    binding.spent = true;
}

fn check_persona(
    issues: &mut Vec<Issue>,
    actor: Actor,
    persona: &Persona,
    bindings: &HashMap<&str, Binding>,
) {
    let base = format!("personas.{}", actor.side().as_str());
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
        check_content(issues, &at, turn.stop_reason, &turn.content);
    }
}

fn check_content(
    issues: &mut Vec<Issue>,
    at: &str,
    stop_reason: StopReason,
    content: &[ContentBlock],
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
