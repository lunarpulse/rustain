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
/// Closed set of key names an `input` step may press. Navigation, submit and `esc` (which
/// closes a frame and sets a card aside for later): no letter, nothing that can answer a
/// decision.
pub const ALLOWED_KEYS: [&str; 14] = [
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
    "esc",
];
/// Every `await` kind, in the order of the ADR's operation table.
pub const AWAIT_KINDS: [&str; 12] = [
    "visible",
    "pair_decision",
    "permission_decision",
    "consent_decision",
    "pair_link",
    "view_link",
    "control_link",
    "ask",
    "fact",
    "answered",
    "held",
    "overlap",
];
/// Every `input` kind.
pub const INPUT_KINDS: [&str; 3] = ["text", "key", "decide"];
/// Every `command` verb (ADR-26-7-01, Amendment 3). A closed set: a scene never carries a
/// shell string.
pub const COMMAND_KINDS: [&str; 4] = ["pair", "peer_revoke", "peer_ping", "join_relay"];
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
    command: Option<SceneCommand>,
}

impl TryFrom<RawStep> for Step {
    type Error = String;

    fn try_from(raw: RawStep) -> Result<Self, String> {
        let operation = match (raw.input, raw.await_, raw.transfer, raw.command) {
            (Some(input), None, None, None) => Operation::Input(input),
            (None, Some(await_), None, None) => Operation::Await(await_),
            (None, None, Some(transfer), None) => Operation::Transfer(transfer),
            (None, None, None, Some(command)) => Operation::Command(command),
            (None, None, None, None) => {
                return Err(
                    "a step needs exactly one of input, await, transfer, command; found none"
                        .into(),
                );
            }
            _ => {
                return Err(
                    "a step needs exactly one of input, await, transfer, command; found more \
                     than one"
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
    Command(SceneCommand),
}

/// A stimulus the runner performs for a side: one of a closed set of verbs, each with the
/// one typed operand it needs. The page prints the by-hand command of each verb.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SceneCommand {
    /// `rustain pair` on srv: the pairing link and the three words.
    Pair {},
    /// Revoke the peer `peer` on this side.
    PeerRevoke { peer: Actor },
    /// Ask whether the peer `peer` is there, without sending it a message.
    PeerPing { peer: Actor },
    /// Point a third, unpaired rustain at the relay (side `stranger`).
    JoinRelay {},
}

impl SceneCommand {
    /// The verb as a scene file spells it.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Pair {} => "pair",
            Self::PeerRevoke { .. } => "peer_revoke",
            Self::PeerPing { .. } => "peer_ping",
            Self::JoinRelay {} => "join_relay",
        }
    }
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
    /// The writer's current peer sender-consent decision.
    ConsentDecision {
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
    /// The recorded provider holds the model turn named `ref`: the request that asked for it
    /// reached the provider with its actor's own credential, and the answer is not yet sent.
    Held {
        #[serde(rename = "ref")]
        reference: String,
        timeout_ms: u64,
    },
    /// One screen of this side shows every one of `texts` at once while the turn named `ref` is
    /// still held; then that turn is released. The overlap is read from the product's own
    /// screen, in one snapshot, never from two separate looks.
    Overlap {
        #[serde(rename = "ref")]
        reference: String,
        texts: Vec<String>,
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
            | Self::ConsentDecision { timeout_ms, .. }
            | Self::PairLink { timeout_ms, .. }
            | Self::ViewLink { timeout_ms, .. }
            | Self::ControlLink { timeout_ms, .. }
            | Self::Ask { timeout_ms, .. }
            | Self::Fact { timeout_ms, .. }
            | Self::Answered { timeout_ms, .. }
            | Self::Held { timeout_ms, .. }
            | Self::Overlap { timeout_ms, .. } => *timeout_ms,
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
    AlwaysAllow,
}

impl Choice {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Deny => "deny",
            Self::AllowOnce => "allow_once",
            Self::AlwaysAllow => "always_allow",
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
    /// A rendezvous: the provider claims this turn when it matches, then does not send it
    /// until a step of the scene releases the hold of this name (`overlap`), within a bound.
    /// It lets a scene show a second event while this model request is still outstanding.
    #[serde(default)]
    pub hold: Option<String>,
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

// ---------------------------------------------------------------------------
// Version 2: the room pack (ADR-26-7-01, Amendment 2).
//
// A second, closed vocabulary beside version 1. The actors are fixed here and never
// declared by a scene file; the relay is a side that is only observed. Version 1's
// operations carry over except the two that only guest links need (`view_link`,
// `control_link`), and a link can only be a pairing link, so `transfer` has one use.
// The room's own screens add their decision kinds, each typed to an actor and a binding.
// ---------------------------------------------------------------------------

/// The scene-file version of the room pack.
pub const ROOM_SCENE_VERSION: u32 = 2;
/// Every room actor, in the order the pack starts them.
pub const ROOM_ACTORS: [&str; 4] = ["dev", "test", "docs", "design"];
/// Every step `side` of the room pack: the four actors and the relay.
pub const ROOM_SIDES: [&str; 5] = ["dev", "test", "docs", "design", "relay"];
/// Closed set of key names a room `input` step may press, with the words the playbook
/// page uses for each.
///
/// Navigation and submit keys, plus the keys the room's own screens fix (EXPERIENCE.md,
/// "Interaction Primitives" and the 28.1 screens). A key that answers an invite or the
/// rooms switch is never here: those are typed `decide` steps.
pub const ROOM_KEYS: [(&str, &str); 26] = [
    ("enter", "Enter"),
    ("esc", "Esc"),
    ("tab", "Tab"),
    ("shift_tab", "Shift+Tab"),
    ("up", "Up"),
    ("down", "Down"),
    ("left", "Left"),
    ("right", "Right"),
    ("page_up", "Page Up"),
    ("page_down", "Page Down"),
    ("home", "Home"),
    ("end", "End"),
    ("space", "Space"),
    ("ctrl_x_enter", "^X Enter"),
    ("ctrl_x_j", "^X j"),
    ("ctrl_x_o", "^X o"),
    ("rooms_turn_on", "[t] Turn on"),
    ("room_new", "[n] New room"),
    ("room_members", "[m] Members"),
    ("room_say", "[r] Say"),
    ("member_invite", "[i] Invite"),
    ("member_coop", "[o] Co-operator"),
    ("room_actions", "[a] Actions"),
    ("room_leave", "[L] Leave"),
    ("invite_limit", "[l] Limit"),
    ("share_summary", "[u] Share this summary"),
];
/// Every room `await` kind.
pub const ROOM_AWAIT_KINDS: [&str; 9] = [
    "visible",
    "pair_decision",
    "permission_decision",
    "pair_link",
    "ask",
    "fact",
    "answered",
    "room_invite_decision",
    "rooms_switch_decision",
];
/// Every room `input` kind.
pub const ROOM_INPUT_KINDS: [&str; 3] = ["text", "key", "decide"];

/// One v2 scene file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomScene {
    pub version: u32,
    pub id: u8,
    pub scene: String,
    pub requires: Vec<u8>,
    pub playbook: Playbook,
    pub steps: Vec<RoomStep>,
    pub personas: RoomPersonas,
}

/// The four rustain instances of the room pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomActor {
    Dev,
    Test,
    Docs,
    Design,
}

impl RoomActor {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Test => "test",
            Self::Docs => "docs",
            Self::Design => "design",
        }
    }
}

/// Who performs a room step: an actor, or the relay (observed only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomSide {
    Dev,
    Test,
    Docs,
    Design,
    Relay,
}

impl RoomSide {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Test => "test",
            Self::Docs => "docs",
            Self::Design => "design",
            Self::Relay => "relay",
        }
    }

    /// The actor behind this side; `None` for the relay.
    #[must_use]
    pub const fn actor(self) -> Option<RoomActor> {
        match self {
            Self::Dev => Some(RoomActor::Dev),
            Self::Test => Some(RoomActor::Test),
            Self::Docs => Some(RoomActor::Docs),
            Self::Design => Some(RoomActor::Design),
            Self::Relay => None,
        }
    }
}

/// An ordered room step: one side doing exactly one thing.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "RawRoomStep")]
pub struct RoomStep {
    pub side: RoomSide,
    pub operation: RoomOperation,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRoomStep {
    side: RoomSide,
    input: Option<RoomInput>,
    #[serde(rename = "await")]
    await_: Option<RoomAwait>,
    transfer: Option<RoomTransfer>,
}

impl TryFrom<RawRoomStep> for RoomStep {
    type Error = String;

    fn try_from(raw: RawRoomStep) -> Result<Self, String> {
        let operation = match (raw.input, raw.await_, raw.transfer) {
            (Some(input), None, None) => RoomOperation::Input(input),
            (None, Some(await_), None) => RoomOperation::Await(await_),
            (None, None, Some(transfer)) => RoomOperation::Transfer(transfer),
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

/// The single operation of a room step.
#[derive(Debug, Clone, PartialEq)]
pub enum RoomOperation {
    Await(RoomAwait),
    Input(RoomInput),
    Transfer(RoomTransfer),
}

/// Wait for typed state from the step's side; capture under a binding name where the kind says so.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoomAwait {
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
    /// The writer's current room invite decision.
    RoomInviteDecision {
        #[serde(rename = "as")]
        binding: String,
        timeout_ms: u64,
    },
    /// The writer's current "Turn rooms on" decision.
    RoomsSwitchDecision {
        #[serde(rename = "as")]
        binding: String,
        timeout_ms: u64,
    },
}

impl RoomAwait {
    #[must_use]
    pub const fn timeout_ms(&self) -> u64 {
        match self {
            Self::Visible { timeout_ms, .. }
            | Self::PairDecision { timeout_ms, .. }
            | Self::PermissionDecision { timeout_ms, .. }
            | Self::PairLink { timeout_ms, .. }
            | Self::Ask { timeout_ms, .. }
            | Self::Fact { timeout_ms, .. }
            | Self::Answered { timeout_ms, .. }
            | Self::RoomInviteDecision { timeout_ms, .. }
            | Self::RoomsSwitchDecision { timeout_ms, .. } => *timeout_ms,
        }
    }
}

/// Local input into the step's own writer.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoomInput {
    Text {
        value: Operand,
    },
    Key {
        value: String,
    },
    Decide {
        #[serde(rename = "ref")]
        reference: String,
        choice: RoomChoice,
    },
}

/// A decision choice. Each decision type accepts only its own pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomChoice {
    Confirm,
    Deny,
    AllowOnce,
    Accept,
    Decline,
    TurnOn,
    KeepOff,
}

impl RoomChoice {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Deny => "deny",
            Self::AllowOnce => "allow_once",
            Self::Accept => "accept",
            Self::Decline => "decline",
            Self::TurnOn => "turn_on",
            Self::KeepOff => "keep_off",
        }
    }
}

/// Move a live pairing link binding straight into another actor's paste handler.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomTransfer {
    #[serde(rename = "ref")]
    pub reference: String,
    pub to: RoomActor,
}

/// Recorded model replies, per actor. `{}` when the scene needs no model work.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomPersonas {
    pub dev: Option<Persona>,
    pub test: Option<Persona>,
    pub docs: Option<Persona>,
    pub design: Option<Persona>,
}

impl RoomPersonas {
    /// The personas present, in actor order.
    pub fn present(&self) -> impl Iterator<Item = (RoomActor, &Persona)> {
        [
            (RoomActor::Dev, &self.dev),
            (RoomActor::Test, &self.test),
            (RoomActor::Docs, &self.docs),
            (RoomActor::Design, &self.design),
        ]
        .into_iter()
        .filter_map(|(actor, persona)| persona.as_ref().map(|persona| (actor, persona)))
    }
}
