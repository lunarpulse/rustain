//! The v1 scene file, as typed data (ADR-26-7-01, "v1 scene contract").
//!
//! This is the closed structural layer: every object rejects unknown fields,
//! `await` and `input` are internally tagged so each kind carries exactly its own
//! operands, and a step is exactly one of `input`, `await`, `transfer`. What a
//! type cannot say (ranges, binding scope, prerequisite order) is
//! [`super::validate`].

use serde::Deserialize;

/// The scene-file version this binary understands.
pub const SCENE_VERSION: u32 = 1;
/// Highest scene number (`id` is `0..=MAX_SCENE_ID`, written as two digits in the file name).
pub const MAX_SCENE_ID: u8 = 99;
/// Longest wait a step may request. A wait is a positive number of milliseconds up to this.
pub const MAX_TIMEOUT_MS: u64 = 30_000;
/// Closed set of key names an `input` step may press. Navigation and submit only:
/// no letter, no `esc`, nothing that can answer a decision.
pub const ALLOWED_KEYS: [&str; 13] = [
    "enter",
    "tab",
    "shift_tab",
    "up",
    "down",
    "left",
    "right",
    "page_up",
    "page_down",
    "home",
    "end",
    "ctrl_x_enter",
    "ctrl_x_j",
];
/// Every `await` kind, in the order of the ADR's operation table.
pub const AWAIT_KINDS: [&str; 9] = [
    "visible",
    "pair_decision",
    "permission_decision",
    "pair_link",
    "view_link",
    "control_link",
    "ask",
    "fact",
    "answered",
];
/// Every `input` kind.
pub const INPUT_KINDS: [&str; 3] = ["text", "key", "decide"];
/// Every step `side`.
pub const SIDES: [&str; 4] = ["hq", "srv", "relay", "stranger"];

/// One v1 scene file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scene {
    pub version: u32,
    pub id: u8,
    pub scene: String,
    pub requires: Vec<u8>,
    pub playbook: Playbook,
    pub steps: Vec<Step>,
    pub personas: Personas,
}

/// What a person reads on the scene's page.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Playbook {
    #[serde(rename = "type")]
    pub instruction: String,
    pub expect: String,
    pub proves: String,
}

/// Who performs a step or owns a binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Hq,
    Srv,
    Relay,
    Stranger,
}

impl Side {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hq => "hq",
            Self::Srv => "srv",
            Self::Relay => "relay",
            Self::Stranger => "stranger",
        }
    }
}

/// The two rustain instances that can hold links and receive a transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    Hq,
    Srv,
}

impl Actor {
    #[must_use]
    pub const fn side(self) -> Side {
        match self {
            Self::Hq => Side::Hq,
            Self::Srv => Side::Srv,
        }
    }
}

/// An ordered step: one side doing exactly one thing.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "RawStep")]
pub struct Step {
    pub side: Side,
    pub operation: Operation,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    side: Side,
    input: Option<Input>,
    #[serde(rename = "await")]
    await_: Option<Await>,
    transfer: Option<Transfer>,
}

impl TryFrom<RawStep> for Step {
    type Error = String;

    fn try_from(raw: RawStep) -> Result<Self, String> {
        let operation = match (raw.input, raw.await_, raw.transfer) {
            (Some(input), None, None) => Operation::Input(input),
            (None, Some(await_), None) => Operation::Await(await_),
            (None, None, Some(transfer)) => Operation::Transfer(transfer),
            (None, None, None) => {
                return Err(
                    "a step needs exactly one of input, await, transfer; found none".into(),
                );
            }
            _ => {
                return Err(
                    "a step needs exactly one of input, await, transfer; found more than one"
                        .into(),
                );
            }
        };
        Ok(Self {
            side: raw.side,
            operation,
        })
    }
}

/// The single operation of a step.
#[derive(Debug, Clone, PartialEq)]
pub enum Operation {
    Await(Await),
    Input(Input),
    Transfer(Transfer),
}

/// Wait for typed state from the step's side; capture under a binding name where the kind says so.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Await {
    /// Rendered text is on screen.
    Visible { text: String, timeout_ms: u64 },
    /// The writer's current pairing decision.
    PairDecision {
        #[serde(rename = "as")]
        binding: String,
        timeout_ms: u64,
    },
    /// The writer's current tool-permission decision.
    PermissionDecision {
        #[serde(rename = "as")]
        binding: String,
        timeout_ms: u64,
    },
    /// A newly issued pairing link.
    PairLink {
        #[serde(rename = "as")]
        binding: String,
        timeout_ms: u64,
    },
    /// A newly issued session view link.
    ViewLink {
        #[serde(rename = "as")]
        binding: String,
        timeout_ms: u64,
    },
    /// A newly issued session control link.
    ControlLink {
        #[serde(rename = "as")]
        binding: String,
        timeout_ms: u64,
    },
    /// The handle of an ask this side submitted.
    Ask {
        #[serde(rename = "as")]
        binding: String,
        timeout_ms: u64,
    },
    /// An actual tool result, public to later steps and model turns.
    Fact {
        #[serde(rename = "as")]
        binding: String,
        timeout_ms: u64,
    },
    /// The correlated answered receipt of a previously bound ask.
    Answered {
        #[serde(rename = "ref")]
        reference: String,
        timeout_ms: u64,
    },
}

impl Await {
    #[must_use]
    pub const fn timeout_ms(&self) -> u64 {
        match self {
            Self::Visible { timeout_ms, .. }
            | Self::PairDecision { timeout_ms, .. }
            | Self::PermissionDecision { timeout_ms, .. }
            | Self::PairLink { timeout_ms, .. }
            | Self::ViewLink { timeout_ms, .. }
            | Self::ControlLink { timeout_ms, .. }
            | Self::Ask { timeout_ms, .. }
            | Self::Fact { timeout_ms, .. }
            | Self::Answered { timeout_ms, .. } => *timeout_ms,
        }
    }
}

/// Local input into the step's own writer.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Input {
    Text {
        value: Operand,
    },
    Key {
        value: String,
    },
    Decide {
        #[serde(rename = "ref")]
        reference: String,
        choice: Choice,
    },
}

/// A decision choice: confirm a pairing, allow a tool call once, or deny either.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Confirm,
    Deny,
    AllowOnce,
}

impl Choice {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Deny => "deny",
            Self::AllowOnce => "allow_once",
        }
    }
}

/// Move a live link binding straight into the other actor's paste handler.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transfer {
    #[serde(rename = "ref")]
    pub reference: String,
    pub to: Actor,
}

/// A literal string or the whole value of a named fact.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum Operand {
    Literal(String),
    Ref(RefOperand),
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefOperand {
    #[serde(rename = "ref")]
    pub reference: String,
}

/// Recorded model replies, per actor. `{}` when the scene needs no model work.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Personas {
    pub hq: Option<Persona>,
    pub srv: Option<Persona>,
}

impl Personas {
    /// The personas present, `hq` first.
    pub fn present(&self) -> impl Iterator<Item = (Actor, &Persona)> {
        [(Actor::Hq, &self.hq), (Actor::Srv, &self.srv)]
            .into_iter()
            .filter_map(|(actor, persona)| persona.as_ref().map(|persona| (actor, persona)))
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Persona {
    pub turns: Vec<Turn>,
}

/// One scripted model response, in the repository's journey vocabulary.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    pub expect: Operand,
    pub content: Vec<ContentBlock>,
    pub stop_reason: StopReason,
    pub usage: Usage,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContentBlock {
    Text {
        text: String,
    },
    ToolUse {
        name: String,
        input: serde_json::Value,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
}

impl StopReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EndTurn => "end_turn",
            Self::ToolUse => "tool_use",
            Self::MaxTokens => "max_tokens",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}
