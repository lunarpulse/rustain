//! Durable per-task work record (Story 24.3, ADR-24-3-01): the closed v1 frame schema, its line
//! encoding, the `prev` hash chain, the bounds, and a reader that refuses what it does not know.
//!
//! A record is references and classes only: no prompt, tool input or output, hook text,
//! environment value, header, credential or raw path. Nothing here performs I/O or reads a
//! clock or an entropy source; the recorder supplies both.

use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::{
    CapabilityToken, ModelTier, PermissionMode, SandboxPolicy, SandboxSession, SandboxStatus,
    ToolRisk,
};

/// The format version this build writes and reads.
pub const FORMAT_VERSION: u8 = 1;
/// One encoded line (frame and newline) is at most this many bytes.
pub const FRAME_MAX_BYTES: usize = 4096;
/// The advisory notice about a record that could not be written starts with this text. It never
/// carries record content, and the turn it concerns keeps going.
pub const NOTICE_PREFIX: &str = "The work record could not be written";
/// Frames per task, terminal reserve included.
pub const TASK_MAX_FRAMES: u32 = 256;
/// Frames of [`TASK_MAX_FRAMES`] kept for the terminal frames.
pub const TERMINAL_RESERVE_FRAMES: u32 = 8;
/// Bytes of the session quota reserved per task for its terminal frame.
pub const TERMINAL_RESERVE_BYTES: u64 = FRAME_MAX_BYTES as u64;
/// All records of one session together.
pub const SESSION_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// `prev` of the first frame.
pub const GENESIS_PREV: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// Longest agent id, tool name and provider/model text kept in a frame.
pub const AGENT_ID_MAX: usize = 128;
pub const TOOL_NAME_MAX: usize = 64;
pub const NAME_MAX: usize = 128;

const ROOT_TAG: &[u8] = b"rustain.workrecord.root.";
const SENDER_TAG: &[u8] = b"rustain.workrecord.sender.";
const HOOK_TAG: &[u8] = b"rustain.workrecord.hook.";
const ISSUER_TAG: &[u8] = b"rustain.workrecord.issuer.";

/// Lowercase hex SHA-256 of the domain tag followed by each length-prefixed part.
fn tagged_digest(tag: &[u8], parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(tag);
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    hex::encode(hasher.finalize())
}

/// Domain-tagged digest of a tool name that is not a built-in one.
pub fn tool_digest(name: &str) -> String {
    tagged_digest(b"rustain.workrecord.tool.", &[name.as_bytes()])
}

/// Lowercase hex SHA-256 of a frame's exact line bytes (without the newline).
pub fn line_digest(line: &[u8]) -> String {
    hex::encode(Sha256::digest(line))
}

/// Truncate `text` to at most `max` bytes on a character boundary.
pub fn bounded(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// A lowercase hex string of a fixed length (`h16`: 32 characters, `h32`: 64).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Hex<const N: usize>(String);

impl<const N: usize> Hex<N> {
    pub fn new(text: String) -> Option<Self> {
        (text.len() == N * 2 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .then_some(Self(text))
    }
    pub fn from_bytes(bytes: &[u8; N]) -> Self {
        Self(hex::encode(bytes))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de, const N: usize> Deserialize<'de> for Hex<N> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(text)
            .ok_or_else(|| serde::de::Error::custom("not lowercase hex of the right length"))
    }
}

pub type H16 = Hex<16>;
pub type H32 = Hex<32>;

/// A key that is always present, `null` when absent (`Option`'s implicit default is refused).
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(d)
}

// ---- enums -------------------------------------------------------------------------------

macro_rules! closed_enum {
    ($(#[$m:meta])* $name:ident { $($variant:ident),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($variant),+ }
    };
}

closed_enum!(Surface {
    Tui,
    Ask,
    Acp,
    Daemon,
    Cron,
    Channel,
    Subagent
});
closed_enum!(Tier {
    CheapAgentic,
    Flagship
});
closed_enum!(Mode {
    Normal,
    Yolo,
    Plan,
    AutoEdit
});
closed_enum!(PolicyClass {
    Permissive,
    ReadOnly,
    WorkspaceWrite
});
closed_enum!(RootKind {
    Workspace,
    Temp,
    Device,
    Toolchain,
    Configured
});
closed_enum!(HooksState {
    Installed,
    NotInstalled
});
closed_enum!(Risk {
    Safe,
    Standard,
    Elevated,
    Blocked
});
closed_enum!(DecisionOutcome { Once, Reject });
closed_enum!(DecisionSource {
    Local,
    Policy,
    Channel,
    Other
});
closed_enum!(ChannelName { Telegram, Slack });
closed_enum!(HookPhaseName {
    BeforeTool,
    AfterTool,
    OnStop
});
closed_enum!(HookOutcomeName {
    NotConfigured,
    NotApplicable,
    Passed,
    QualityFailed,
    Refused,
    InfrastructureFailed,
    Cancelled
});
closed_enum!(HookDetail {
    PlanMode,
    Restricted,
    NonLocalTurn,
    PeerTainted,
    ConfinementUnavailable,
    WorkspaceNotBound,
    WorkspaceOverlapsProtected,
    ExecutableChanged,
    UnclassifiedExit,
    Signalled,
    DeadlineExceeded,
    StartFailed,
    ProtocolViolation,
    CleanupUncertain,
    Internal
});
closed_enum!(Provenance {
    Observed,
    Unknown,
    Unmarked
});
closed_enum!(ChildOutcome {
    Completed,
    Failed,
    Cancelled
});
closed_enum!(EndOutcome {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
    MaxTurns,
    Limit
});
closed_enum!(Gap {
    AuxCall,
    InterruptedCall,
    UnattributedRows,
    WriteFailed,
    Capped
});

impl From<ModelTier> for Tier {
    fn from(tier: ModelTier) -> Self {
        match tier {
            ModelTier::CheapAgentic => Self::CheapAgentic,
            ModelTier::Flagship => Self::Flagship,
        }
    }
}

impl From<PermissionMode> for Mode {
    fn from(mode: PermissionMode) -> Self {
        match mode {
            PermissionMode::Normal => Self::Normal,
            PermissionMode::Yolo => Self::Yolo,
            PermissionMode::Plan => Self::Plan,
            PermissionMode::AutoEdit => Self::AutoEdit,
        }
    }
}

impl From<ToolRisk> for Risk {
    fn from(risk: ToolRisk) -> Self {
        match risk {
            ToolRisk::Safe => Self::Safe,
            ToolRisk::Standard => Self::Standard,
            ToolRisk::Elevated => Self::Elevated,
            ToolRisk::Blocked => Self::Blocked,
        }
    }
}

// ---- frame bodies --------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub id: String,
    pub surface: Surface,
    #[serde(deserialize_with = "present")]
    pub parent_task: Option<H16>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
    pub tier: Tier,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Constraint {
    pub allowed: u64,
    pub max_depth: u32,
    pub max_subset: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetAmount {
    pub requests: u64,
    pub cost_micros: u64,
}

/// The immutable grant fields of ADR-14-2-02 (never mutable consumption).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthoritySnapshot {
    pub token: H32,
    #[serde(deserialize_with = "present")]
    pub parent_token: Option<H32>,
    pub capabilities: u64,
    pub scope: String,
    pub constraint: Constraint,
    pub budget: BudgetAmount,
    #[serde(deserialize_with = "present")]
    pub not_after_ms: Option<u64>,
    #[serde(deserialize_with = "present")]
    pub uses_limit: Option<u32>,
    #[serde(deserialize_with = "present")]
    pub issuer: Option<H32>,
}

impl AuthoritySnapshot {
    pub fn from_token(token: &CapabilityToken) -> Self {
        Self {
            token: H32::from_bytes(&token.id.0),
            parent_token: token.parent.as_ref().map(|p| H32::from_bytes(&p.0)),
            capabilities: token.capabilities.0,
            scope: bounded(token.scope.as_str(), NAME_MAX),
            constraint: Constraint {
                allowed: token.constraint.allowed.0,
                max_depth: u32::try_from(token.constraint.max_depth).unwrap_or(u32::MAX),
                max_subset: token.constraint.max_subset.0,
            },
            budget: BudgetAmount {
                requests: token.budget.requests,
                cost_micros: token.budget.cost_micros,
            },
            not_after_ms: token.not_after,
            uses_limit: token.uses_limit,
            issuer: token.issuer.as_ref().map(|peer| {
                H32::new(tagged_digest(ISSUER_TAG, &[peer.as_str().as_bytes()]))
                    .expect("a digest is 64 hex characters")
            }),
        }
    }
}

/// One sandbox root: its class, depth and a domain-tagged digest of the canonical path; never
/// the path text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Root {
    pub kind: RootKind,
    pub depth: u16,
    pub sha256: H32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxSnapshot {
    pub policy: PolicyClass,
    pub network: bool,
    pub backend: String,
    pub enforcing: bool,
    pub off: bool,
    pub roots: Vec<Root>,
    pub read_only: Vec<Root>,
}

/// The locations a root is classified against.
pub struct RootContext<'a> {
    pub workspace: &'a Path,
    pub temp: &'a Path,
}

fn classify(path: &Path, session: &SandboxSession, ctx: &RootContext<'_>) -> RootKind {
    if path == ctx.workspace {
        RootKind::Workspace
    } else if session.configured_roots.iter().any(|root| root == path) {
        RootKind::Configured
    } else if path.starts_with(ctx.temp) || path.starts_with("/tmp") || path.starts_with("/var/tmp")
    {
        RootKind::Temp
    } else if path.starts_with("/dev") {
        RootKind::Device
    } else {
        RootKind::Toolchain
    }
}

fn root_of(path: &Path, session: &SandboxSession, ctx: &RootContext<'_>) -> Root {
    root_for(path, classify(path, session, ctx))
}

/// The record of a root of a known kind: its depth and the digest of its path, never the path.
pub fn root_for(path: &Path, kind: RootKind) -> Root {
    use std::os::unix::ffi::OsStrExt;
    Root {
        kind,
        depth: u16::try_from(path.components().count()).unwrap_or(u16::MAX),
        sha256: H32::new(tagged_digest(ROOT_TAG, &[path.as_os_str().as_bytes()]))
            .expect("a digest is 64 hex characters"),
    }
}

impl SandboxSnapshot {
    /// The effective policy of `mode` under `session`, said plainly: an unavailable backend or a
    /// sandbox that is off is `enforcing: false`, never omitted. `backend` and `network` come
    /// from the resolved status (`landlock`, `seatbelt`, `noop` or `none`; network open unless the backend
    /// enforces its restriction), never from the configured selector or the bare request.
    pub fn of(session: &SandboxSession, mode: PermissionMode, ctx: &RootContext<'_>) -> Self {
        let policy = SandboxPolicy::from_mode(mode, &session.scope);
        let enforcing =
            matches!(session.status, SandboxStatus::Enforced { .. }) && !session.scope.off;
        let (class, requested_network, roots, read_only) = match &policy {
            SandboxPolicy::Permissive => (PolicyClass::Permissive, true, Vec::new(), Vec::new()),
            SandboxPolicy::ReadOnly { network } => {
                (PolicyClass::ReadOnly, *network, Vec::new(), Vec::new())
            }
            SandboxPolicy::WorkspaceWrite {
                writable_roots,
                read_only_paths,
                network,
            } => (
                PolicyClass::WorkspaceWrite,
                *network,
                writable_roots
                    .iter()
                    .map(|p| root_of(p, session, ctx))
                    .collect(),
                read_only_paths
                    .iter()
                    .map(|p| root_of(p, session, ctx))
                    .collect(),
            ),
        };
        // The effective restriction, from the resolved status and not from the request: a policy
        // that asks for no network on a host that cannot enforce it (Landlock ABI < 4, no
        // backend, sandbox off) leaves the network open.
        // (Landlock restricts TCP only from ABI 4: below it the ruleset installs no network rule
        // whatever the mode asks for.)
        let network_enforced = matches!(
            session.status,
            SandboxStatus::Enforced {
                network_enforced: true,
                abi: 4..,
                ..
            }
        );
        Self {
            policy: class,
            network: requested_network || !(enforcing && network_enforced),
            // The backend that was resolved, not the `[sandbox].adapter` selector (`auto`).
            backend: match &session.status {
                SandboxStatus::Enforced { .. } => "landlock",
                SandboxStatus::Off => "noop",
                // 23.16 makes no enforcement claim before native macOS evidence (23.5), so the
                // record names the mechanism but stays `enforcing: false`; a refused session
                // runs no tool command at all and confines nothing.
                SandboxStatus::MacosEnforced { .. } => "seatbelt",
                SandboxStatus::Unavailable { .. }
                | SandboxStatus::NotSupported { .. }
                | SandboxStatus::MacosRefused { .. } => "none",
            }
            .to_owned(),
            enforcing,
            off: session.scope.off,
            roots,
            read_only,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeginBody {
    pub agent: Agent,
    pub model: ModelRef,
    pub mode: Mode,
    #[serde(deserialize_with = "present")]
    pub authority: Option<AuthoritySnapshot>,
    pub sandbox: SandboxSnapshot,
    pub hooks: HooksState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelBody {
    pub model: ModelRef,
    pub call: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityBody {
    #[serde(deserialize_with = "present")]
    pub authority: Option<AuthoritySnapshot>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxBody {
    pub mode: Mode,
    pub sandbox: SandboxSnapshot,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelRef {
    pub kind: ChannelName,
    pub sender_sha256: H32,
    pub sender_len: u8,
}

/// The sender of a channel decision, as digest and length only (Open question 3).
pub fn sender_ref(kind: ChannelName, raw: &str) -> ChannelRef {
    let kind_text: &[u8] = match kind {
        ChannelName::Telegram => b"telegram",
        ChannelName::Slack => b"slack",
    };
    ChannelRef {
        kind,
        sender_sha256: H32::new(tagged_digest(SENDER_TAG, &[kind_text, raw.as_bytes()]))
            .expect("a digest is 64 hex characters"),
        sender_len: u8::try_from(raw.len()).unwrap_or(u8::MAX),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionBody {
    pub tool: String,
    pub risk: Risk,
    pub outcome: DecisionOutcome,
    pub source: DecisionSource,
    #[serde(deserialize_with = "present")]
    pub channel: Option<ChannelRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookBody {
    pub phase: HookPhaseName,
    pub outcome: HookOutcomeName,
    #[serde(deserialize_with = "present")]
    pub detail: Option<HookDetail>,
    #[serde(deserialize_with = "present")]
    pub call: Option<H32>,
    #[serde(deserialize_with = "present")]
    pub evidence_len: Option<u32>,
    #[serde(deserialize_with = "present")]
    pub evidence_sha256: Option<H32>,
    pub truncated: bool,
    pub repair: bool,
}

/// Length and domain-tagged digest of the bounded hook evidence, derived in memory; the text is
/// never stored.
pub fn evidence_ref(task: &str, retained: &[u8]) -> (u32, H32) {
    (
        u32::try_from(retained.len()).unwrap_or(u32::MAX),
        H32::new(tagged_digest(HOOK_TAG, &[task.as_bytes(), retained]))
            .expect("a digest is 64 hex characters"),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CostTokens {
    #[serde(rename = "in")]
    pub input: u32,
    #[serde(rename = "out")]
    pub output: u32,
    pub parent_ctx: u32,
    #[serde(deserialize_with = "present")]
    pub cache_creation: Option<u32>,
    #[serde(deserialize_with = "present")]
    pub cache_read: Option<u32>,
    #[serde(deserialize_with = "present")]
    pub reasoning: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildRef {
    pub id: String,
    pub operation: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CostBody {
    pub call: u32,
    pub provider: String,
    pub model: String,
    pub tokens: CostTokens,
    pub provenance: Provenance,
    pub priced: bool,
    #[serde(deserialize_with = "present")]
    pub cost_micros: Option<u64>,
    #[serde(deserialize_with = "present")]
    pub child: Option<ChildRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildTokens {
    #[serde(rename = "in")]
    pub input: u32,
    #[serde(rename = "out")]
    pub output: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildBody {
    pub child_id: String,
    pub token: H32,
    pub outcome: ChildOutcome,
    pub tokens: ChildTokens,
    pub priced: bool,
    #[serde(deserialize_with = "present")]
    pub cost_micros: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Totals {
    pub calls: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cost_micros: u64,
    pub unpriced_calls: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityTotals {
    pub consumed: BudgetAmount,
    pub refunded: BudgetAmount,
    pub revoked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndBody {
    pub outcome: EndOutcome,
    pub complete: bool,
    pub gaps: Vec<Gap>,
    pub totals: Totals,
    #[serde(deserialize_with = "present")]
    pub authority: Option<AuthorityTotals>,
}

/// Reserved for 24.4: no 24.3 writer emits it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealBody {
    pub alg: String,
    pub head: H32,
    #[serde(deserialize_with = "present")]
    pub signature: Option<String>,
    #[serde(deserialize_with = "present")]
    pub signer: Option<String>,
}

/// The kind-specific part of a frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    Begin(BeginBody),
    Model(ModelBody),
    Authority(AuthorityBody),
    Sandbox(SandboxBody),
    Decision(DecisionBody),
    Hook(HookBody),
    Cost(CostBody),
    Child(ChildBody),
    End(EndBody),
    Seal(SealBody),
}

impl Body {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Begin(_) => "begin",
            Self::Model(_) => "model",
            Self::Authority(_) => "authority",
            Self::Sandbox(_) => "sandbox",
            Self::Decision(_) => "decision",
            Self::Hook(_) => "hook",
            Self::Cost(_) => "cost",
            Self::Child(_) => "child",
            Self::End(_) => "end",
            Self::Seal(_) => "seal",
        }
    }

    /// Frames that close a task. They are written from the task's reserved capacity.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::End(_) | Self::Seal(_))
    }

    fn to_value(&self) -> Value {
        let value = match self {
            Self::Begin(b) => serde_json::to_value(b),
            Self::Model(b) => serde_json::to_value(b),
            Self::Authority(b) => serde_json::to_value(b),
            Self::Sandbox(b) => serde_json::to_value(b),
            Self::Decision(b) => serde_json::to_value(b),
            Self::Hook(b) => serde_json::to_value(b),
            Self::Cost(b) => serde_json::to_value(b),
            Self::Child(b) => serde_json::to_value(b),
            Self::End(b) => serde_json::to_value(b),
            Self::Seal(b) => serde_json::to_value(b),
        };
        value.expect("a frame body is plain data")
    }

    fn from_map(kind: &str, rest: Map<String, Value>) -> Result<Self, String> {
        fn body<T: DeserializeOwned>(rest: Map<String, Value>) -> Result<T, String> {
            serde_json::from_value(Value::Object(rest)).map_err(|e| e.to_string())
        }
        Ok(match kind {
            "begin" => Self::Begin(body(rest)?),
            "model" => Self::Model(body(rest)?),
            "authority" => Self::Authority(body(rest)?),
            "sandbox" => Self::Sandbox(body(rest)?),
            "decision" => Self::Decision(body(rest)?),
            "hook" => Self::Hook(body(rest)?),
            "cost" => Self::Cost(body(rest)?),
            "child" => Self::Child(body(rest)?),
            "end" => Self::End(body(rest)?),
            "seal" => Self::Seal(body(rest)?),
            other => return Err(format!("unknown frame kind `{other}`")),
        })
    }
}

/// One decoded frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub seq: u32,
    pub task: H16,
    pub at_ms: i64,
    pub prev: H32,
    pub body: Body,
}

impl Frame {
    /// The frame as JSON, in the shape it was written (common keys, then the kind's).
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("v".into(), FORMAT_VERSION.into());
        map.insert("seq".into(), self.seq.into());
        map.insert("task".into(), self.task.as_str().into());
        map.insert("at_ms".into(), self.at_ms.into());
        map.insert("kind".into(), self.body.kind().into());
        map.insert("prev".into(), self.prev.as_str().into());
        if let Value::Object(rest) = self.body.to_value() {
            map.extend(rest);
        }
        Value::Object(map)
    }
}

// ---- encoding ------------------------------------------------------------------------------

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("the frame is {0} bytes, more than the {FRAME_MAX_BYTES} byte limit")]
    TooLarge(usize),
}

/// The state of one task's chain: the next `seq` and the digest the next frame must carry.
#[derive(Clone, Debug)]
pub struct Chain {
    task: H16,
    next_seq: u32,
    prev: String,
}

impl Chain {
    pub fn new(task: H16) -> Self {
        Self {
            task,
            next_seq: 0,
            prev: GENESIS_PREV.to_owned(),
        }
    }

    pub fn task(&self) -> &H16 {
        &self.task
    }

    pub fn next_seq(&self) -> u32 {
        self.next_seq
    }

    /// The exact line (with its newline) for `body`, advancing the chain. A line over
    /// [`FRAME_MAX_BYTES`] is refused and the chain does not advance.
    pub fn encode(&mut self, at_ms: i64, body: &Body) -> Result<Vec<u8>, FrameError> {
        let mut map = Map::new();
        map.insert("v".into(), FORMAT_VERSION.into());
        map.insert("seq".into(), self.next_seq.into());
        map.insert("task".into(), self.task.as_str().into());
        map.insert("at_ms".into(), at_ms.into());
        map.insert("kind".into(), body.kind().into());
        map.insert("prev".into(), self.prev.clone().into());
        if let Value::Object(rest) = body.to_value() {
            map.extend(rest);
        }
        let mut line = serde_json::to_vec(&Value::Object(map)).expect("a frame is plain data");
        if line.len() + 1 > FRAME_MAX_BYTES {
            return Err(FrameError::TooLarge(line.len() + 1));
        }
        self.prev = line_digest(&line);
        self.next_seq += 1;
        line.push(b'\n');
        Ok(line)
    }
}

// ---- reading -------------------------------------------------------------------------------

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReadError {
    #[error("unsupported format: frame version {0} is newer than this build reads")]
    Unsupported(u64),
    #[error("corrupt record at line {line}: {reason}")]
    Corrupt { line: usize, reason: String },
    #[error("chain_broken at frame {seq}: its `prev` does not match the previous frame's bytes")]
    ChainBroken { seq: u32 },
}

/// How a record ended, as far as the file can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// No `end` frame: the process ended mid-task, or a tail was lost (indistinguishable).
    Open,
    Ended(EndOutcome),
}

/// A decoded record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub frames: Vec<Frame>,
    pub status: Status,
    /// The last line was cut mid-write: reported, not parsed.
    pub torn_tail: bool,
    /// A `seal` frame carries a signature: signed by a later version, never verified here.
    pub signature_present: bool,
}

impl Record {
    pub fn task(&self) -> Option<&H16> {
        self.frames.first().map(|f| &f.task)
    }
    pub fn begin(&self) -> Option<&BeginBody> {
        self.frames.iter().find_map(|f| match &f.body {
            Body::Begin(b) => Some(b),
            _ => None,
        })
    }
    pub fn end(&self) -> Option<&EndBody> {
        self.frames.iter().find_map(|f| match &f.body {
            Body::End(b) => Some(b),
            _ => None,
        })
    }
}

/// Decode one task's file. A newer `v` is refused first; an unknown kind or field is corrupt; an
/// edited frame breaks the chain at the frame after it; a torn last line is reported and the
/// frames before it are kept.
pub fn read(bytes: &[u8]) -> Result<Record, ReadError> {
    let torn_tail = !bytes.is_empty() && !bytes.ends_with(b"\n");
    let complete = if torn_tail {
        bytes.rsplit_once_newline()
    } else {
        bytes
    };
    let mut frames: Vec<Frame> = Vec::new();
    let mut prev = GENESIS_PREV.to_owned();
    let mut ended = None;
    let mut signature_present = false;
    // `complete` is empty or ends with a newline: the last split segment is always empty. The
    // lines are walked lazily and the per-line and per-task bounds are enforced as they are met,
    // so a hostile file is refused at its first excess line without ever indexing the rest.
    let mut lines = complete.split(|b| *b == b'\n').peekable();
    let mut index = 0usize;
    while let Some(line) = lines.next() {
        if lines.peek().is_none() {
            break;
        }
        let line_no = index + 1;
        let corrupt = |reason: String| ReadError::Corrupt {
            line: line_no,
            reason,
        };
        if index >= TASK_MAX_FRAMES as usize {
            return Err(corrupt(format!(
                "more than the {TASK_MAX_FRAMES} frames a task may have"
            )));
        }
        if line.len() + 1 > FRAME_MAX_BYTES {
            return Err(corrupt(format!(
                "a frame is more than the {FRAME_MAX_BYTES} byte limit"
            )));
        }
        index += 1;
        let value: Value = serde_json::from_slice(line).map_err(|e| corrupt(e.to_string()))?;
        let Value::Object(mut map) = value else {
            return Err(corrupt("a frame is a JSON object".into()));
        };
        match map.get("v") {
            Some(Value::Number(n)) if n.as_u64() == Some(u64::from(FORMAT_VERSION)) => {}
            Some(Value::Number(n)) if n.as_u64().is_some_and(|v| v > u64::from(FORMAT_VERSION)) => {
                return Err(ReadError::Unsupported(n.as_u64().unwrap_or(0)));
            }
            _ => return Err(corrupt("`v` is missing or not a supported version".into())),
        }
        let mut take = |key: &str| {
            map.remove(key)
                .ok_or_else(|| corrupt(format!("missing `{key}`")))
        };
        let _v = take("v")?;
        let seq = take("seq")?
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| corrupt("`seq` is not a u32".into()))?;
        let task: H16 =
            serde_json::from_value(take("task")?).map_err(|e| corrupt(e.to_string()))?;
        let at_ms = take("at_ms")?
            .as_i64()
            .ok_or_else(|| corrupt("`at_ms` is not an integer".into()))?;
        let kind = take("kind")?
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| corrupt("`kind` is not text".into()))?;
        let frame_prev: H32 =
            serde_json::from_value(take("prev")?).map_err(|e| corrupt(e.to_string()))?;
        let body = Body::from_map(&kind, map).map_err(corrupt)?;
        if seq as usize != frames.len() {
            return Err(corrupt(format!("`seq` {seq} is out of order")));
        }
        if let Some(first) = frames.first()
            && first.task != task
        {
            return Err(corrupt("a frame names another task".into()));
        }
        if frames.is_empty() != matches!(body, Body::Begin(_)) {
            return Err(corrupt(
                "`begin` must be, and only be, the first frame".into(),
            ));
        }
        if frame_prev.as_str() != prev {
            return Err(ReadError::ChainBroken { seq });
        }
        if ended.is_some() && !matches!(body, Body::Seal(_)) {
            return Err(corrupt("a frame follows `end`".into()));
        }
        match &body {
            Body::End(end) => ended = Some(end.outcome),
            Body::Seal(seal) => {
                let hex_sig = seal.signature.as_deref().is_none_or(|s| {
                    !s.is_empty()
                        && s.len() % 2 == 0
                        && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                });
                if seal.alg != "sha256" || !hex_sig {
                    return Err(ReadError::Corrupt {
                        line: line_no,
                        reason: "malformed seal".into(),
                    });
                }
                signature_present |= seal.signature.is_some();
            }
            _ => {}
        }
        prev = line_digest(line);
        frames.push(Frame {
            seq,
            task,
            at_ms,
            prev: frame_prev,
            body,
        });
    }
    Ok(Record {
        frames,
        status: ended.map_or(Status::Open, Status::Ended),
        torn_tail,
        signature_present,
    })
}

/// The first declared v1 field bound a frame of `record` breaks, if any. The reader accepts any
/// string; a writer never writes one over these bounds (`bounded`), so a longer one was written
/// by something else. Checked on the receipt path, export and verify alike.
pub fn first_bound_violation(record: &Record) -> Option<&'static str> {
    let name = |text: &str| text.len() > NAME_MAX;
    let model = |m: &ModelRef| name(&m.provider) || name(&m.model);
    for frame in &record.frames {
        let broken = match &frame.body {
            Body::Begin(b) => (b.agent.id.len() > AGENT_ID_MAX)
                .then_some("the agent id is over its bound")
                .or_else(|| model(&b.model).then_some("a model name is over its bound"))
                .or_else(|| {
                    b.authority
                        .as_ref()
                        .is_some_and(|a| name(&a.scope))
                        .then_some("the authority scope is over its bound")
                }),
            Body::Model(b) => model(&b.model).then_some("a model name is over its bound"),
            Body::Authority(b) => b
                .authority
                .as_ref()
                .is_some_and(|a| name(&a.scope))
                .then_some("the authority scope is over its bound"),
            Body::Cost(b) => (name(&b.provider)
                || name(&b.model)
                || b.child.as_ref().is_some_and(|c| name(&c.id)))
            .then_some("a name is over its bound"),
            Body::Child(b) => name(&b.child_id).then_some("a child id is over its bound"),
            Body::Decision(b) => {
                (b.tool.len() > TOOL_NAME_MAX).then_some("a tool name is over its bound")
            }
            _ => None,
        };
        if broken.is_some() {
            return broken;
        }
    }
    None
}

trait RsplitOnceNewline {
    fn rsplit_once_newline(&self) -> &[u8];
}

impl RsplitOnceNewline for [u8] {
    /// Everything up to and including the last newline (empty when there is none).
    fn rsplit_once_newline(&self) -> &[u8] {
        match self.iter().rposition(|b| *b == b'\n') {
            Some(at) => &self[..=at],
            None => &[],
        }
    }
}

// ---- money ---------------------------------------------------------------------------------

/// One conversion of a call's USD cost to integer micro-USD, round-half-away-from-zero. A
/// non-finite, negative or unrepresentable value is unpriced (`None`), never zero.
pub fn micros_from_usd(usd: f64) -> Option<u64> {
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    let micros = (usd * 1_000_000.0).round();
    (micros < u64::MAX as f64).then_some(micros as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn micro_dollars_round_half_up_and_refuse_nonsense() {
        assert_eq!(micros_from_usd(0.0000004), Some(0));
        assert_eq!(micros_from_usd(0.0000005), Some(1));
        assert_eq!(micros_from_usd(f64::NAN), None);
        assert_eq!(micros_from_usd(-1.0), None);
        assert_eq!(micros_from_usd(f64::INFINITY), None);
    }

    #[test]
    fn a_digest_never_equals_its_text() {
        let sender = sender_ref(ChannelName::Telegram, "12345");
        assert_eq!(sender.sender_len, 5);
        assert!(!sender.sender_sha256.as_str().contains("12345"));
    }

    // ---- R7: every String field of the closed v1 schema against its declared bound ------------

    fn text(len: usize) -> String {
        "x".repeat(len)
    }

    fn model_ref(provider: String, model: String) -> ModelRef {
        ModelRef {
            provider,
            model,
            tier: Tier::Flagship,
        }
    }

    fn authority(scope: String) -> AuthoritySnapshot {
        AuthoritySnapshot {
            token: H32::from_bytes(&[1; 32]),
            parent_token: None,
            capabilities: 0,
            scope,
            constraint: Constraint {
                allowed: 0,
                max_depth: 0,
                max_subset: 0,
            },
            budget: BudgetAmount::default(),
            not_after_ms: None,
            uses_limit: None,
            issuer: None,
        }
    }

    fn sandbox(backend: String) -> SandboxSnapshot {
        SandboxSnapshot {
            policy: PolicyClass::Permissive,
            network: true,
            backend,
            enforcing: false,
            off: true,
            roots: vec![],
            read_only: vec![],
        }
    }

    fn begin(agent: String, model: ModelRef, scope: Option<String>, backend: String) -> Body {
        Body::Begin(BeginBody {
            agent: Agent {
                id: agent,
                surface: Surface::Ask,
                parent_task: None,
            },
            model,
            mode: Mode::Normal,
            authority: scope.map(authority),
            sandbox: sandbox(backend),
            hooks: HooksState::NotInstalled,
        })
    }

    fn cost(provider: String, model: String, child: Option<String>) -> Body {
        Body::Cost(CostBody {
            call: 0,
            provider,
            model,
            tokens: CostTokens {
                input: 0,
                output: 0,
                parent_ctx: 0,
                cache_creation: None,
                cache_read: None,
                reasoning: None,
            },
            provenance: Provenance::Observed,
            priced: false,
            cost_micros: None,
            child: child.map(|id| ChildRef { id, operation: 0 }),
        })
    }

    fn record_with(body: Body) -> Record {
        Record {
            frames: vec![Frame {
                seq: 0,
                task: H16::from_bytes(&[2; 16]),
                at_ms: 1,
                prev: H32::from_bytes(&[0; 32]),
                body,
            }],
            status: Status::Open,
            torn_tail: false,
            signature_present: false,
        }
    }

    /// Each row: a field, its declared bound (`None`: the schema declares none, only the frame
    /// size caps it) and a frame that carries `len` bytes in exactly that field. A new String
    /// field breaks a struct literal above, so it cannot be added without a row here.
    #[test]
    fn every_string_field_of_the_v1_schema_is_checked_against_its_declared_bound() {
        type Make = fn(String) -> Body;
        let rows: Vec<(&str, Option<usize>, Make)> = vec![
            ("begin.agent.id", Some(AGENT_ID_MAX), |t| {
                begin(t, model_ref("p".into(), "m".into()), None, "b".into())
            }),
            ("begin.model.provider", Some(NAME_MAX), |t| {
                begin("a".into(), model_ref(t, "m".into()), None, "b".into())
            }),
            ("begin.model.model", Some(NAME_MAX), |t| {
                begin("a".into(), model_ref("p".into(), t), None, "b".into())
            }),
            ("begin.authority.scope", Some(NAME_MAX), |t| {
                begin(
                    "a".into(),
                    model_ref("p".into(), "m".into()),
                    Some(t),
                    "b".into(),
                )
            }),
            ("begin.sandbox.backend", None, |t| {
                begin("a".into(), model_ref("p".into(), "m".into()), None, t)
            }),
            ("model.model.provider", Some(NAME_MAX), |t| {
                Body::Model(ModelBody {
                    model: model_ref(t, "m".into()),
                    call: 0,
                })
            }),
            ("model.model.model", Some(NAME_MAX), |t| {
                Body::Model(ModelBody {
                    model: model_ref("p".into(), t),
                    call: 0,
                })
            }),
            ("authority.authority.scope", Some(NAME_MAX), |t| {
                Body::Authority(AuthorityBody {
                    authority: Some(authority(t)),
                })
            }),
            ("sandbox.sandbox.backend", None, |t| {
                Body::Sandbox(SandboxBody {
                    mode: Mode::Normal,
                    sandbox: sandbox(t),
                })
            }),
            ("decision.tool", Some(TOOL_NAME_MAX), |t| {
                Body::Decision(DecisionBody {
                    tool: t,
                    risk: Risk::Safe,
                    outcome: DecisionOutcome::Once,
                    source: DecisionSource::Local,
                    channel: None,
                })
            }),
            ("cost.provider", Some(NAME_MAX), |t| {
                cost(t, "m".into(), None)
            }),
            ("cost.model", Some(NAME_MAX), |t| cost("p".into(), t, None)),
            ("cost.child.id", Some(NAME_MAX), |t| {
                cost("p".into(), "m".into(), Some(t))
            }),
            ("child.child_id", Some(NAME_MAX), |t| {
                Body::Child(ChildBody {
                    child_id: t,
                    token: H32::from_bytes(&[3; 32]),
                    outcome: ChildOutcome::Completed,
                    tokens: ChildTokens {
                        input: 0,
                        output: 0,
                    },
                    priced: false,
                    cost_micros: None,
                })
            }),
        ];
        for (field, bound, make) in rows {
            match bound {
                Some(max) => {
                    assert_eq!(
                        first_bound_violation(&record_with(make(text(max)))),
                        None,
                        "{field} at its bound"
                    );
                    assert!(
                        first_bound_violation(&record_with(make(text(max + 1)))).is_some(),
                        "{field} one over its bound is accepted"
                    );
                }
                None => assert_eq!(
                    first_bound_violation(&record_with(make(text(3000)))),
                    None,
                    "{field} has no declared bound"
                ),
            }
        }
    }
}
