use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

pub use crate::domain::models::P2pConfigState;
use crate::domain::models::{P2pPeerSpec, PeerId, PinnedKey};
use crate::domain::services::peer_dial::{PeerDialVerdict, peer_dial_verdict};
use crate::infrastructure::paths::workspace_p2p_config_path;

// Unlike the A2A parser, this transport allowlist is deliberately fail-closed:
// reject unknown fields so a typo cannot silently disable operator policy.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceRoot {
    #[serde(default)]
    listen: bool,
    #[serde(default)]
    agents: UniqueAgents,
}

#[derive(Debug, Default)]
struct UniqueAgents(BTreeMap<String, PeerInput>);

impl<'de> serde::Deserialize<'de> for UniqueAgents {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniqueAgentsVisitor;

        impl<'de> Visitor<'de> for UniqueAgentsVisitor {
            type Value = UniqueAgents;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an agents object with unique aliases")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut agents = BTreeMap::new();
                while let Some((alias, input)) = map.next_entry::<String, PeerInput>()? {
                    if agents.insert(alias.clone(), input).is_some() {
                        return Err(<A::Error as serde::de::Error>::custom(format!(
                            "duplicate transport peer alias {alias:?}"
                        )));
                    }
                }
                Ok(UniqueAgents(agents))
            }
        }

        deserializer.deserialize_map(UniqueAgentsVisitor)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerInput {
    #[serde(default, rename = "pinnedKey", alias = "pinned_key")]
    pinned_key: Option<PinnedKeyInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PinnedKeyInput {
    alg: String,
    x: String,
    #[serde(default)]
    kid: Option<String>,
}

/// Read the listener trigger from `.rustain/p2p.json`.
///
/// This stays outside the `p2p` feature gate so a binary that cannot honor an
/// enabled listener fails loudly instead of silently ignoring operator intent.
pub fn p2p_listener_requested(path: &Path) -> Result<bool, String> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };
    let root: WorkspaceRoot = serde_json::from_str(&content)
        .map_err(|error| format!("invalid JSON in {}: {error}", path.display()))?;
    Ok(root.listen)
}

/// Load the transport-specific allowlist without a feature gate.
///
/// A build without the `p2p` adapter must still reject malformed operator
/// configuration loudly instead of silently treating it as an empty list.
pub fn load_workspace_p2p_config(path: &Path) -> P2pConfigState {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return P2pConfigState::Absent;
        }
        Err(error) => {
            return P2pConfigState::Malformed {
                reason: format!("failed to read {}: {error}", path.display()),
            };
        }
    };
    parse_workspace_p2p_config(&content, path)
}

/// Judge one already-read `.rustain/p2p.json` document with the strict loader's
/// rules (unknown fields, duplicate aliases and duplicate identities are
/// `Malformed`). `origin` only names the file in a `Malformed` reason.
///
/// A forwarding service that admits by this roster (Story 26.1) reads one
/// bounded snapshot through a safe descriptor and judges it here, so that
/// service and the peer transport can never disagree about what a roster says.
pub fn parse_workspace_p2p_config(content: &str, origin: &Path) -> P2pConfigState {
    let root: WorkspaceRoot = match serde_json::from_str(content) {
        Ok(root) => root,
        Err(error) => {
            return P2pConfigState::Malformed {
                reason: format!("invalid JSON in {}: {error}", origin.display()),
            };
        }
    };
    if let Some(reason) = non_object_boundary(content) {
        return P2pConfigState::Malformed {
            reason: format!("invalid roster shape in {}: {reason}", origin.display()),
        };
    }
    match peers_from_root(root) {
        Ok(peers) => P2pConfigState::Present(peers),
        Err(reason) => P2pConfigState::Malformed { reason },
    }
}

/// serde's derived structs also accept a JSON **array** (positionally), so an
/// array-shaped peer entry would decode as a peer with no pin while its valid
/// siblings stay admitted. The roster is a document of objects: the root, the
/// `agents` map, every peer entry and every pinned key must be one. (Duplicate
/// fields and duplicate aliases are still rejected by the typed parse.)
fn non_object_boundary(content: &str) -> Option<&'static str> {
    let value: serde_json::Value = serde_json::from_str(content).ok()?;
    let Some(root) = value.as_object() else {
        return Some("the document is not an object");
    };
    let agents = root.get("agents")?;
    let Some(agents) = agents.as_object() else {
        return Some("`agents` is not an object");
    };
    for entry in agents.values() {
        let Some(entry) = entry.as_object() else {
            return Some("a peer entry is not an object");
        };
        for key in ["pinnedKey", "pinned_key"] {
            // `null` (like an absent key) is an unpinned alias, which the
            // loader, the writer and the dial verdict have always accepted.
            if entry
                .get(key)
                .is_some_and(|pin| !pin.is_object() && !pin.is_null())
            {
                return Some("a pinned key is not an object");
            }
        }
    }
    None
}

fn peers_from_root(root: WorkspaceRoot) -> Result<Vec<P2pPeerSpec>, String> {
    let mut peers = Vec::with_capacity(root.agents.0.len());
    let mut aliases_by_identity = BTreeMap::<String, String>::new();
    for (id, input) in root.agents.0 {
        if id.trim().is_empty() {
            return Err("transport peer id must not be empty or whitespace".to_owned());
        }
        let pinned_key = match input.pinned_key {
            Some(pin) => Some(
                PinnedKey::parse(&pin.alg, pin.x, pin.kid)
                    .map_err(|error| format!("invalid transport peer {id:?}: {error}"))?,
            ),
            None => None,
        };
        if let Some(pin) = pinned_key.as_ref() {
            let peer_id = pin
                .peer_id()
                .map_err(|error| format!("invalid transport peer {id:?}: {error}"))?;
            if let Some(first_alias) =
                aliases_by_identity.insert(peer_id.as_str().to_owned(), id.clone())
            {
                return Err(format!(
                    "transport peers {first_alias:?} and {id:?} pin the same identity; one peer \
                     must have one alias"
                ));
            }
        }
        peers.push(P2pPeerSpec::new(id, pinned_key));
    }
    Ok(peers)
}

/// Re-read the transport list and apply the pure verdict core.
///
/// This seam intentionally reads only `.rustain/p2p.json`; the independent
/// `.rustain/a2a.json` HTTP admission policy cannot relax transport access.
pub fn peer_dial_verdict_from_workspace(workspace: &Path, peer_id: &PeerId) -> PeerDialVerdict {
    let config = load_workspace_p2p_config(&workspace_p2p_config_path(workspace));
    peer_dial_verdict(peer_id, &config)
}

// ---------------------------------------------------------------------------
// The writer (Story 18.4b, AC3) — the FIRST writer on this path.
// ---------------------------------------------------------------------------
//
// # Why this is a read-modify-write over raw JSON, never over `WorkspaceRoot`
//
// A typed round-trip through the structs above is itself the lossy rewrite AC3
// forbids, in three separate ways:
//
// * `PeerInput::pinned_key` carries `rename = "pinnedKey", alias =
//   "pinned_key"`, so re-serializing silently renames an operator's
//   `pinned_key` to `pinnedKey`.
// * `listen` is `#[serde(default)]`, so re-serializing injects a
//   security-relevant `"listen": false` the operator never wrote.
// * `agents` is a `BTreeMap`, so hand-authored alias order is re-sorted.
//
// `deny_unknown_fields` already means an unknown field cannot survive a read at
// all — such a file is `Malformed` and this writer refuses it rather than
// clobbering it. So preserving unknown fields is not the hazard; preserving
// **spelling, defaults and order** is, and that is what [`Ordered`] plus
// `RawValue` deliver: every key keeps its source position, every untouched
// value keeps its source text, and only the one entry being changed is
// re-emitted. Indentation is normalized to two spaces; no field, spelling,
// default or ordering is lost.

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize as _, Deserializer};
use serde_json::value::RawValue;

/// A JSON object deserialized into its **source key order**.
///
/// `serde_json::Map` is a `BTreeMap` in this build (`preserve_order` is off),
/// so parsing to `serde_json::Value` would re-sort every object. This keeps the
/// operator's order.
struct Ordered<V>(Vec<(String, V)>);

impl<'de, V: serde::Deserialize<'de>> serde::Deserialize<'de> for Ordered<V> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OrderedVisitor<V>(std::marker::PhantomData<V>);
        impl<'de, V: serde::Deserialize<'de>> Visitor<'de> for OrderedVisitor<V> {
            type Value = Ordered<V>;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Ordered<V>, A::Error> {
                let mut out = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, V>()? {
                    out.push((key, value));
                }
                Ok(Ordered(out))
            }
        }
        deserializer.deserialize_map(OrderedVisitor(std::marker::PhantomData))
    }
}

/// The pinned-key value of one entry, kept in the operator's own key order.
enum PinValue {
    /// A JSON object: its leaf fields as `(key, raw JSON text)` in source order.
    Object(Vec<(String, String)>),
    /// Anything else the operator wrote there (`null`, most plausibly), kept
    /// verbatim so a rewrite does not silently drop it.
    Raw(String),
}

/// One `agents` entry, carrying enough to re-emit it faithfully.
pub(crate) struct AgentEntry {
    alias: String,
    /// The operator's spelling of the pinned-key field. `None` for an entry that
    /// carried none; a new field then uses [`DEFAULT_PIN_FIELD`].
    pin_field: Option<String>,
    /// The pinned-key value, read from the file or set by this writer.
    pin: Option<PinValue>,
}

impl AgentEntry {
    /// Replace this entry's pinned key, keeping the operator's field spelling.
    fn set_pin(&mut self, key: &PinnedKey) {
        let mut fields = vec![
            ("alg".to_owned(), json_string("EdDSA")),
            ("x".to_owned(), json_string(&key.x)),
        ];
        if let Some(kid) = key.kid.as_deref() {
            fields.push(("kid".to_owned(), json_string(kid)));
        }
        self.pin = Some(PinValue::Object(fields));
    }
}

/// The canonical spelling used for a **new** entry. An existing entry keeps the
/// operator's spelling.
const DEFAULT_PIN_FIELD: &str = "pinnedKey";

/// Cross-process guard for one complete read-modify-write transaction.
///
/// `pub(crate)` because Story 18.4d's sibling reach store needs exactly this
/// transaction discipline. Reusing it is the point: a second hand-rolled
/// `flock` + temp + rename would be a second chance to get one of the six steps
/// wrong.
pub(crate) struct P2pConfigWriteLock {
    file: Option<std::fs::File>,
    #[cfg(not(unix))]
    path: std::path::PathBuf,
}

/// What an authority decision's attempt on the roster lock came to.
pub(crate) enum DecisionLock {
    /// The lock, held.
    Held(P2pConfigWriteLock),
    /// The directory the roster, the routes and the ledger live in does not exist: no
    /// writer has ever created any of them. Every writer creates it *before* it takes the
    /// lock, so a decision that finds it absent precedes every mutation.
    NothingWritten,
    /// The holder kept the lock for the whole wait.
    Busy,
}

impl P2pConfigWriteLock {
    /// [`Self::acquire`] for an authority **decision** (a reader): gives up after `within`
    /// instead of waiting for the holder, so a long holder (the owner's handoff, held
    /// across an await) can only make that decision answer *unknown*; and creates nothing
    /// when nothing was ever written. Always one attempt at least.
    #[cfg(unix)]
    pub(crate) fn acquire_for_decision(
        path: &Path,
        within: std::time::Duration,
    ) -> Result<DecisionLock, String> {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let parent = path
            .parent()
            .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
        match std::fs::metadata(parent) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(DecisionLock::NothingWritten);
            }
            Err(error) => return Err(format!("reading {}: {error}", parent.display())),
        }
        let lock_path = path.with_extension("json.lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .map_err(|error| format!("opening config lock {}: {error}", lock_path.display()))?;
        let started = std::time::Instant::now();
        loop {
            // SAFETY: `file` owns this descriptor for the guard's lifetime.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(DecisionLock::Held(Self { file: Some(file) }));
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::WouldBlock {
                return Err(format!("locking config {}: {error}", lock_path.display()));
            }
            if started.elapsed() >= within {
                return Ok(DecisionLock::Busy);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// [`Self::acquire_for_decision`] where no bounded wait exists: the plain lock.
    #[cfg(not(unix))]
    pub(crate) fn acquire_for_decision(
        path: &Path,
        _within: std::time::Duration,
    ) -> Result<DecisionLock, String> {
        Self::acquire(path).map(DecisionLock::Held)
    }

    pub(crate) fn acquire(path: &Path) -> Result<Self, String> {
        let parent = path
            .parent()
            .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
        let lock_path = path.with_extension("json.lock");

        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd as _;
            use std::os::unix::fs::OpenOptionsExt as _;

            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&lock_path)
                .map_err(|error| format!("opening config lock {}: {error}", lock_path.display()))?;
            // SAFETY: `file` owns this descriptor for the guard's lifetime.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(format!(
                    "locking config {}: {}",
                    lock_path.display(),
                    std::io::Error::last_os_error()
                ));
            }
            Ok(Self { file: Some(file) })
        }

        #[cfg(not(unix))]
        {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&lock_path)
                .map_err(|error| {
                    format!(
                        "config {} is already being updated or its lock is stale: {error}",
                        path.display()
                    )
                })?;
            Ok(Self {
                file: Some(file),
                path: lock_path,
            })
        }
    }
}

impl Drop for P2pConfigWriteLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd as _;
            if let Some(file) = self.file.as_ref() {
                // SAFETY: `file` still owns this descriptor.
                unsafe {
                    libc::flock(file.as_raw_fd(), libc::LOCK_UN);
                }
            }
        }
        #[cfg(not(unix))]
        {
            drop(self.file.take());
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Pin `key` under `alias` in `.rustain/p2p.json`, creating the file if absent.
///
/// Refuses without writing when the existing file cannot be parsed: a file
/// whose contents are unknown is not a file to overwrite. This is the roster's own writer:
/// it knows nothing of pairing authority (the journal), so a caller that must refuse a
/// collision with it goes through the authority's transaction.
pub fn pin_peer_in_workspace_config(
    path: &Path,
    alias: &str,
    key: &PinnedKey,
) -> Result<(), String> {
    // Validate before touching the filesystem, as the writer always has.
    let offered_id = offered_identity(alias, key)?;
    let lock = P2pConfigWriteLock::acquire(path)?;
    pin_offered(path, alias, key, &offered_id, &lock)
}

fn offered_identity(alias: &str, key: &PinnedKey) -> Result<PeerId, String> {
    if alias.trim().is_empty() {
        return Err("transport peer alias must not be empty or whitespace".to_owned());
    }
    key.peer_id()
        .map_err(|error| format!("invalid offered transport key: {error}"))
}

/// [`pin_peer_in_workspace_config`] for a caller that already holds the roster lock
/// (flock is not re-entrant across descriptors).
pub(crate) fn pin_peer_locked(
    path: &Path,
    alias: &str,
    key: &PinnedKey,
    lock: &P2pConfigWriteLock,
) -> Result<(), String> {
    pin_offered(path, alias, key, &offered_identity(alias, key)?, lock)
}

fn pin_offered(
    path: &Path,
    alias: &str,
    key: &PinnedKey,
    offered_id: &PeerId,
    lock: &P2pConfigWriteLock,
) -> Result<(), String> {
    rewrite_p2p_config(
        path,
        |agents, current| match decide_pin(alias, offered_id, current)
            .map_err(|conflict| conflict.to_string())?
        {
            PinDecision::AlreadyPinned => Ok(false),
            PinDecision::Pin => {
                apply_pin(agents, alias, key);
                Ok(true)
            }
        },
        lock,
    )
}

/// Why a key cannot be pinned into a roster snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinConflict {
    /// The alias already pins a different identity.
    AliasPinsOther {
        alias: String,
        on_file: PeerId,
        offered: PeerId,
    },
    /// The identity is already pinned under a different alias.
    IdentityPinnedAs { offered: PeerId, alias: String },
}

impl std::fmt::Display for PinConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AliasPinsOther {
                alias,
                on_file,
                offered,
            } => write!(
                f,
                "alias {alias:?} now pins {on_file}; refusing to replace it with {offered}"
            ),
            Self::IdentityPinnedAs { offered, alias } => write!(
                f,
                "identity {offered} is already pinned as {alias:?}; one peer must have one alias"
            ),
        }
    }
}

/// What pinning one key into a roster snapshot comes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PinDecision {
    /// The alias already carries exactly this identity: nothing to write.
    AlreadyPinned,
    /// Add the pin (new alias, or an alias that had no pin).
    Pin,
}

/// The single rule for adding a pin to a roster, shared by `peer add` and the
/// two-pin transaction so the two can never disagree about a conflict.
pub(crate) fn decide_pin(
    alias: &str,
    offered_id: &PeerId,
    current: &[P2pPeerSpec],
) -> Result<PinDecision, PinConflict> {
    if let Some(existing) = current.iter().find(|peer| peer.id == alias) {
        match existing.pinned_identity() {
            Some(on_file) if on_file == *offered_id => return Ok(PinDecision::AlreadyPinned),
            Some(on_file) => {
                return Err(PinConflict::AliasPinsOther {
                    alias: alias.to_owned(),
                    on_file,
                    offered: offered_id.clone(),
                });
            }
            None => {}
        }
    }
    if let Some(existing) = current
        .iter()
        .find(|peer| peer.id != alias && peer.pinned_identity().as_ref() == Some(offered_id))
    {
        return Err(PinConflict::IdentityPinnedAs {
            offered: offered_id.clone(),
            alias: existing.id.clone(),
        });
    }
    Ok(PinDecision::Pin)
}

pub(crate) fn apply_pin(agents: &mut Vec<AgentEntry>, alias: &str, key: &PinnedKey) {
    match agents.iter_mut().find(|entry| entry.alias == alias) {
        Some(entry) => entry.set_pin(key),
        None => {
            let mut entry = AgentEntry {
                alias: alias.to_owned(),
                pin_field: None,
                pin: None,
            };
            entry.set_pin(key);
            agents.push(entry);
        }
    }
}

/// Remove `alias` from `.rustain/p2p.json`.
pub fn remove_peer_from_workspace_config(path: &Path, alias: &str) -> Result<(), String> {
    let lock = P2pConfigWriteLock::acquire(path)?;
    remove_peer_locked(path, alias, &lock)
}

/// One roster entry to remove, exactly: `alias` carrying exactly `key` (a peer identity), or
/// carrying no pin at all when `key` is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExactEntry {
    pub(crate) alias: String,
    pub(crate) key: Option<String>,
}

impl ExactEntry {
    fn is(&self, peer: &P2pPeerSpec) -> bool {
        peer.id == self.alias
            && match (&self.key, peer.pinned_identity()) {
                (Some(key), Some(identity)) => identity.as_str() == key,
                (None, None) => true,
                _ => false,
            }
    }
}

/// Whether the roster at `path` still carries any of `entries` exactly.
pub(crate) fn carries_any(path: &Path, entries: &[ExactEntry]) -> Result<bool, String> {
    match load_workspace_p2p_config(path) {
        P2pConfigState::Absent => Ok(false),
        P2pConfigState::Malformed { reason } => Err(reason),
        P2pConfigState::Present(peers) => Ok(peers
            .iter()
            .any(|peer| entries.iter().any(|entry| entry.is(peer)))),
    }
}

/// A digest of the roster file's exact bytes (`absent` when there is no file): the
/// pre- and post-image a migration step records.
pub(crate) fn roster_digest(path: &Path) -> Result<String, String> {
    use sha2::Digest as _;
    match std::fs::read(path) {
        Ok(bytes) => Ok(sha2::Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok("absent".to_owned()),
        Err(error) => Err(format!("failed to read {}: {error}", path.display())),
    }
}

/// Remove exactly `entries` (an alias that now names another key, or no longer exists, is a
/// successor's or somebody's own and is left alone), in one rewrite, under the roster lock
/// the caller holds.
pub(crate) fn remove_exact_locked(
    path: &Path,
    entries: &[ExactEntry],
    lock: &P2pConfigWriteLock,
) -> Result<(), String> {
    rewrite_p2p_config(
        path,
        |agents, current| {
            let doomed: Vec<&str> = current
                .iter()
                .filter(|peer| entries.iter().any(|entry| entry.is(peer)))
                .map(|peer| peer.id.as_str())
                .collect();
            if doomed.is_empty() {
                return Ok(false);
            }
            agents.retain(|entry| !doomed.contains(&entry.alias.as_str()));
            Ok(true)
        },
        lock,
    )
}

/// [`remove_peer_from_workspace_config`] for a caller that holds the roster lock.
pub(crate) fn remove_peer_locked(
    path: &Path,
    alias: &str,
    lock: &P2pConfigWriteLock,
) -> Result<(), String> {
    rewrite_p2p_config(
        path,
        |agents, current| {
            if !current.iter().any(|peer| peer.id == alias) {
                return Ok(false);
            }
            agents.retain(|entry| entry.alias != alias);
            Ok(true)
        },
        lock,
    )
}

/// Parse, mutate the ordered `agents` list, then re-emit and rename into place,
/// under the roster lock the caller holds.
fn rewrite_p2p_config(
    path: &Path,
    mutate: impl FnOnce(&mut Vec<AgentEntry>, &[P2pPeerSpec]) -> Result<bool, String>,
    _lock: &P2pConfigWriteLock,
) -> Result<(), String> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => Some(content),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };

    let current = match content.as_deref() {
        Some(content) => {
            let typed: WorkspaceRoot = serde_json::from_str(content)
                .map_err(|error| format!("invalid JSON in {}: {error}", path.display()))?;
            peers_from_root(typed)
                .map_err(|reason| format!("invalid config in {}: {reason}", path.display()))?
        }
        None => Vec::new(),
    };
    let (root_keys, mut agents) = read_ordered(content.as_deref(), path)?;
    if !mutate(&mut agents, &current)? {
        return Ok(());
    }

    let body = emit_p2p_config(&root_keys, &agents)?;
    write_config_atomically_planned(path, ".p2p-config-", &body, source_facts(path))
}

/// A roster's top-level keys and `agents` entries in their source order, each
/// carrying enough to be re-emitted faithfully.
type OrderedRoster = (Vec<(String, Option<String>)>, Vec<AgentEntry>);

/// Read the roster text (if any) into its ordered form. `origin` only names the
/// file in a refusal.
pub(crate) fn read_ordered(content: Option<&str>, origin: &Path) -> Result<OrderedRoster, String> {
    let mut root_keys: Vec<(String, Option<String>)> = Vec::new();
    let mut agents: Vec<AgentEntry> = Vec::new();
    if let Some(content) = content {
        let root: Ordered<Box<RawValue>> = serde_json::from_str(content)
            .map_err(|error| format!("invalid JSON in {}: {error}", origin.display()))?;
        for (field, raw) in root.0 {
            if field == "agents" {
                let listed: Ordered<Box<RawValue>> =
                    serde_json::from_str(raw.get()).map_err(|error| {
                        format!("invalid \"agents\" object in {}: {error}", origin.display())
                    })?;
                for (alias, entry_raw) in listed.0 {
                    let fields: Ordered<Box<RawValue>> = serde_json::from_str(entry_raw.get())
                        .map_err(|error| {
                            format!("invalid entry {alias:?} in {}: {error}", origin.display())
                        })?;
                    let mut pin_field = None;
                    let mut pin = None;
                    for (name, value) in fields.0 {
                        if name != "pinnedKey" && name != "pinned_key" {
                            return Err(format!(
                                "entry {alias:?} in {} carries an unrecognised field {name:?}; \
                                 refusing to rewrite it",
                                origin.display()
                            ));
                        }
                        pin_field = Some(name);
                        pin = Some(
                            match serde_json::from_str::<Ordered<Box<RawValue>>>(value.get()) {
                                Ok(leaves) => PinValue::Object(
                                    leaves
                                        .0
                                        .into_iter()
                                        .map(|(key, leaf)| (key, leaf.get().to_owned()))
                                        .collect(),
                                ),
                                Err(_) => PinValue::Raw(value.get().trim().to_owned()),
                            },
                        );
                    }
                    agents.push(AgentEntry {
                        alias,
                        pin_field,
                        pin,
                    });
                }
                root_keys.push((field, None));
            } else {
                root_keys.push((field, Some(raw.get().to_owned())));
            }
        }
    }
    if !root_keys.iter().any(|(field, _)| field == "agents") {
        root_keys.push(("agents".to_owned(), None));
    }
    Ok((root_keys, agents))
}

/// Facts about the roster being replaced, read from ONE opened descriptor so
/// the mode, the group and the ACL cannot describe three different files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceFacts {
    pub(crate) mode: u32,
    pub(crate) gid: u32,
    /// A POSIX ACL attribute exists (or could not be ruled out).
    pub(crate) acl: bool,
}

/// How a replacement roster is made: the final mode, and the group to give it
/// before it is exposed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WritePlan {
    pub(crate) mode: u32,
    pub(crate) chown: Option<u32>,
}

/// Decide the replacement's mode and group from the old file's facts (pure, so
/// every branch is testable with any ids).
///
/// A file with no group bits to keep is the ordinary case and changes nothing
/// (`0600`, the writer's own group). When group bits are kept, the group must
/// carry over, and a file with an ACL cannot be replaced faithfully at all, so
/// that is refused and the old file is left alone.
pub(crate) fn plan_write(
    source: Option<SourceFacts>,
    new_file_gid: u32,
) -> Result<WritePlan, String> {
    let Some(source) = source else {
        return Ok(WritePlan {
            mode: 0o600,
            chown: None,
        });
    };
    // The existing **read** bits (`0o644` at most: a rewrite never adds write
    // access for anyone), owner read/write forced.
    let mode = (source.mode & 0o644) | 0o600;
    if mode & 0o070 == 0 {
        return Ok(WritePlan { mode, chown: None });
    }
    if source.acl {
        return Err(
            "the existing file carries a POSIX ACL that a replacement would silently drop; it \
             was left unchanged. Remove the ACL (or its group bits) and run this again."
                .to_owned(),
        );
    }
    let chown = match group_action(Some(source.gid), mode, new_file_gid) {
        GroupAction::Chown(gid) => Some(gid),
        GroupAction::Keep => None,
    };
    Ok(WritePlan { mode, chown })
}

/// Open the roster once (never following a symlink) and read its facts.
/// `None` when there is no regular file to take them from.
fn source_facts(path: &Path) -> Option<SourceFacts> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        #[cfg(target_os = "linux")]
        let acl = {
            // SAFETY: live descriptor, NUL-terminated name, size query.
            let returned = unsafe {
                libc::fgetxattr(
                    file.as_raw_fd(),
                    c"system.posix_acl_access".as_ptr(),
                    std::ptr::null_mut(),
                    0,
                )
            };
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            // Only "no such attribute" / "no ACLs here" rule an ACL out.
            returned >= 0 || !matches!(errno, libc::ENODATA | libc::ENOTSUP)
        };
        #[cfg(not(target_os = "linux"))]
        let acl = false;
        Some(SourceFacts {
            mode: metadata.mode() & 0o7777,
            gid: metadata.gid(),
            acl,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// What a replacement roster must do about its group.
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code))]
enum GroupAction {
    /// The new file's group is already right, or no group can read it anyway.
    Keep,
    /// Give the new file this group before it replaces the old one.
    Chown(u32),
}

/// Mode bits alone do not keep a service group able to read: a `0640` roster
/// owned by group `G` replaced by a file in the writer's own group would hand
/// the read bit to the wrong group. So whenever group bits are kept, the old
/// file's group must carry over (decision made here, pure so it can be tested
/// with any pair of ids).
#[cfg_attr(not(unix), allow(dead_code))]
fn group_action(old_gid: Option<u32>, mode: u32, new_file_gid: u32) -> GroupAction {
    match old_gid {
        Some(old) if mode & 0o070 != 0 && old != new_file_gid => GroupAction::Chown(old),
        _ => GroupAction::Keep,
    }
}

/// Re-emit the document.
///
/// Preserves the operator's top-level key order, alias order, pinned-key field
/// spelling and pinned-key leaf order, and omits any key they never wrote —
/// notably `listen`, whose absence is not the same claim as `"listen": false`.
/// Indentation is normalized to two spaces; nothing else about the file changes.
pub(crate) fn emit_p2p_config(
    root_keys: &[(String, Option<String>)],
    agents: &[AgentEntry],
) -> Result<String, String> {
    let mut out = String::from("{\n");
    for (index, (field, raw)) in root_keys.iter().enumerate() {
        out.push_str("  ");
        out.push_str(&json_string(field));
        out.push_str(": ");
        match raw {
            // Every non-`agents` key `deny_unknown_fields` permits is the scalar
            // `listen`, so its raw text is a single line and travels verbatim.
            Some(raw) => out.push_str(raw.trim()),
            None => out.push_str(&emit_agents(agents, 1)),
        }
        if index + 1 < root_keys.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("}\n");
    Ok(out)
}

fn emit_agents(agents: &[AgentEntry], depth: usize) -> String {
    if agents.is_empty() {
        return "{}".to_owned();
    }
    let pad = "  ".repeat(depth + 1);
    let mut out = String::from("{\n");
    for (index, entry) in agents.iter().enumerate() {
        out.push_str(&pad);
        out.push_str(&json_string(&entry.alias));
        out.push_str(": ");
        out.push_str(&emit_entry(entry, depth + 1));
        if index + 1 < agents.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str(&"  ".repeat(depth));
    out.push('}');
    out
}

fn emit_entry(entry: &AgentEntry, depth: usize) -> String {
    let Some(pin) = entry.pin.as_ref() else {
        return "{}".to_owned();
    };
    let field = entry.pin_field.as_deref().unwrap_or(DEFAULT_PIN_FIELD);
    let pad = "  ".repeat(depth + 1);
    let mut out = String::from("{\n");
    out.push_str(&pad);
    out.push_str(&json_string(field));
    out.push_str(": ");
    match pin {
        PinValue::Raw(raw) => out.push_str(raw),
        PinValue::Object(leaves) => out.push_str(&emit_leaves(leaves, depth + 1)),
    }
    out.push('\n');
    out.push_str(&"  ".repeat(depth));
    out.push('}');
    out
}

fn emit_leaves(leaves: &[(String, String)], depth: usize) -> String {
    if leaves.is_empty() {
        return "{}".to_owned();
    }
    let pad = "  ".repeat(depth + 1);
    let mut out = String::from("{\n");
    for (index, (key, raw)) in leaves.iter().enumerate() {
        out.push_str(&pad);
        out.push_str(&json_string(key));
        out.push_str(": ");
        out.push_str(raw.trim());
        if index + 1 < leaves.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str(&"  ".repeat(depth));
    out.push('}');
    out
}

fn json_string(value: &str) -> String {
    serde_json::Value::String(value.to_owned()).to_string()
}

/// Temp-then-rename with mode `0o600` before the rename, so the final file is
/// never world-readable even momentarily (`auth_store` and `key_store`
/// precedents). An interrupted write leaves the previous file intact.
///
/// `prefix` names the temporary file so a directory listing during a write says
/// which store is being replaced.
pub(crate) fn write_config_atomically(path: &Path, prefix: &str, body: &str) -> Result<(), String> {
    write_config_atomically_planned(path, prefix, body, None)
}

/// The atomic writer, with the replaced file's facts when its read bits and
/// group are to be kept (the roster). Order matters and is the point: the
/// temporary file is created owner-only (`0600`), given its final group, filled,
/// and only then given its final mode, so group bits never exist on a file whose
/// group is wrong or whose content is half-written. A failure to carry the group
/// over aborts before anything is replaced.
fn write_config_atomically_planned(
    path: &Path,
    prefix: &str,
    body: &str,
    source: Option<SourceFacts>,
) -> Result<(), String> {
    use std::io::Write as _;

    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;

    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix).suffix(".tmp").rand_bytes(16);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o600));
    }
    let mut temporary = builder
        .tempfile_in(parent)
        .map_err(|error| format!("creating a temporary file: {error}"))?;
    #[cfg(unix)]
    let new_file_gid = {
        use std::os::unix::fs::MetadataExt as _;
        temporary
            .as_file()
            .metadata()
            .map_err(|error| format!("reading the temporary file's group: {error}"))?
            .gid()
    };
    #[cfg(not(unix))]
    let new_file_gid = 0;
    let plan = plan_write(source, new_file_gid)?;
    #[cfg(unix)]
    if let Some(gid) = plan.chown {
        // Refuse, leaving the old file in place, rather than expose a roster
        // whose group differs from the one that could read the old one.
        std::os::unix::fs::fchown(temporary.as_file(), None, Some(gid)).map_err(|error| {
            format!(
                "could not keep the group of the existing file ({error}); it was left \
                 unchanged. Run this as an account in that group, or as root."
            )
        })?;
    }
    temporary
        .write_all(body.as_bytes())
        .map_err(|error| format!("writing a temporary file: {error}"))?;
    atomic_trace::note("write");
    // Every metadata change lands **before** the final file sync, so the sync makes
    // the file's content and its final mode durable together (R2). Group and other read
    // bits appear only now, after the content, and the file is still unreachable under
    // its name until the rename.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = plan.mode;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))
            .map_err(|error| format!("chmod {mode:o}: {error}"))?;
    }
    #[cfg(not(unix))]
    let _ = plan;
    atomic_trace::note("metadata");
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| format!("fsync: {error}"))?;
    atomic_trace::note("file-sync");
    temporary
        .persist(path)
        .map_err(|error| format!("rename: {}", error.error))?;
    atomic_trace::note("rename");
    // From here the file is visible but not yet durable: an error below leaves it
    // **durability-unknown**, and the pairing journal's barrier (taken before any
    // transition consumes the file) is what settles that, never the fact that the
    // bytes read back.
    sync_directory_of(path)
}

/// The order of one atomic replacement's steps (test builds), so a test can assert
/// that metadata precedes the final file sync, and that the directory sync is last.
#[cfg(test)]
pub(crate) mod atomic_trace {
    thread_local! {
        static STEPS: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    pub(crate) fn note(step: &'static str) {
        STEPS.with(|steps| steps.borrow_mut().push(step));
    }
    /// The steps this thread's replacements took since the last call.
    pub(crate) fn take() -> Vec<&'static str> {
        STEPS.with(|steps| std::mem::take(&mut *steps.borrow_mut()))
    }
}

/// Non-test builds record nothing.
#[cfg(not(test))]
mod atomic_trace {
    pub(super) fn note(_step: &'static str) {}
}

/// The durability barrier for a file's directory entry: open the directory afresh
/// and sync it. Atomic replacement is the temp file's sync, the rename and **this**;
/// a reader that sees the new bytes has not established the last step. Called after
/// every rename, and again, by the pairing journal, before any transition consumes a
/// file whose earlier write may have failed here.
pub(crate) fn sync_directory_of(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    #[cfg(test)]
    if let Some(error) = dir_sync_fault::check(parent) {
        return Err(error);
    }
    #[cfg(unix)]
    std::fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("syncing config directory: {error}"))?;
    #[cfg(not(unix))]
    let _ = parent;
    atomic_trace::note("dir-sync");
    Ok(())
}

/// Failure injection at the **actual** parent-directory sync (test builds): the call
/// every atomic replacement and every durability barrier makes returns an error
/// while a fault is armed for that directory, exactly where a failed `fsync(dir)`
/// would, and succeeds again once it is healed.
#[cfg(test)]
pub(crate) mod dir_sync_fault {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    #[derive(Default)]
    struct Fault {
        /// Syncs that still succeed before the failures begin.
        skip: usize,
        /// Failures left; `None`: until healed.
        remaining: Option<usize>,
        armed: bool,
        attempts: usize,
    }

    static FAULTS: std::sync::LazyLock<parking_lot::Mutex<HashMap<PathBuf, Fault>>> =
        std::sync::LazyLock::new(Default::default);

    /// Fail the directory sync of `dir` `times` times (`None`: until [`heal`]).
    pub(crate) fn inject(dir: &Path, times: Option<usize>) {
        inject_after(dir, 0, times);
    }

    /// Let the next `skip` syncs of `dir` succeed, then fail `times` of them (`None`:
    /// until [`heal`]): the way a test makes one particular write's directory sync, the
    /// one after its rename, the one that fails.
    pub(crate) fn inject_after(dir: &Path, skip: usize, times: Option<usize>) {
        let mut faults = FAULTS.lock();
        let fault = faults.entry(dir.to_path_buf()).or_default();
        fault.skip = skip;
        fault.remaining = times;
        fault.armed = true;
    }

    /// Stop failing `dir`'s sync.
    pub(crate) fn heal(dir: &Path) {
        if let Some(fault) = FAULTS.lock().get_mut(dir) {
            fault.armed = false;
        }
    }

    /// How many syncs of `dir` have been attempted since the first fault was armed.
    pub(crate) fn attempts(dir: &Path) -> usize {
        FAULTS.lock().get(dir).map_or(0, |fault| fault.attempts)
    }

    pub(super) fn check(dir: &Path) -> Option<String> {
        let mut faults = FAULTS.lock();
        let fault = faults.entry(dir.to_path_buf()).or_default();
        fault.attempts += 1;
        if !fault.armed {
            return None;
        }
        if fault.skip > 0 {
            fault.skip -= 1;
            return None;
        }
        match fault.remaining.as_mut() {
            Some(0) => {
                fault.armed = false;
                return None;
            }
            Some(left) => *left -= 1,
            None => {}
        }
        Some("syncing config directory: input/output error (injected at the sync)".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_group_read_bit_needs_the_old_files_group() {
        // Same group, or no group bits to keep: nothing to do.
        assert_eq!(group_action(Some(50), 0o640, 50), GroupAction::Keep);
        assert_eq!(group_action(Some(50), 0o600, 99), GroupAction::Keep);
        assert_eq!(group_action(None, 0o640, 99), GroupAction::Keep);
        // A service group reads the old file; the writer's own group must not
        // silently take over.
        assert_eq!(group_action(Some(50), 0o640, 99), GroupAction::Chown(50));
        assert_eq!(group_action(Some(50), 0o644, 99), GroupAction::Chown(50));
        assert_eq!(group_action(Some(50), 0o660, 99), GroupAction::Chown(50));
    }

    const KEY: &str = "Er3I-w3X6BYuien3GHWnGU-eTCPXdvxWk3AC5mN_EFo";

    fn facts(mode: u32, gid: u32, acl: bool) -> Option<SourceFacts> {
        Some(SourceFacts { mode, gid, acl })
    }

    /// Every branch of the replacement plan (SEC-04), with any ids.
    #[test]
    fn the_write_plan_covers_new_ordinary_group_and_acl_files() {
        // A new file: owner-only, nothing to carry over.
        assert_eq!(
            plan_write(None, 99),
            Ok(WritePlan {
                mode: 0o600,
                chown: None
            })
        );
        // The ordinary workspace (no group bits): unchanged, even with another
        // group, and an ACL there changes nothing (no group bits are kept).
        for acl in [false, true] {
            assert_eq!(
                plan_write(facts(0o100600, 50, acl), 99),
                Ok(WritePlan {
                    mode: 0o600,
                    chown: None
                })
            );
        }
        assert_eq!(
            plan_write(facts(0o100604, 50, false), 99),
            Ok(WritePlan {
                mode: 0o604,
                chown: None
            }),
            "other-read only: no group to preserve"
        );
        // Group bits kept, same group: just the mode.
        assert_eq!(
            plan_write(facts(0o100640, 50, false), 50),
            Ok(WritePlan {
                mode: 0o640,
                chown: None
            })
        );
        // Group bits kept, different group: the group must be carried over.
        assert_eq!(
            plan_write(facts(0o100640, 50, false), 99),
            Ok(WritePlan {
                mode: 0o640,
                chown: Some(50)
            })
        );
        // Write bits are never added or kept.
        assert_eq!(
            plan_write(facts(0o100666, 50, false), 99),
            Ok(WritePlan {
                mode: 0o644,
                chown: Some(50)
            })
        );
        // Group bits plus an ACL: refuse (the ACL would silently vanish).
        let refused = plan_write(facts(0o100640, 50, true), 50).unwrap_err();
        assert!(refused.contains("left unchanged"), "{refused}");
    }

    /// CE-261-07: `pinnedKey: null` is an unpinned alias, as before. It loads,
    /// admits only the valid pin, and the writer keeps it.
    #[test]
    fn an_alias_with_a_null_pinned_key_still_loads_and_the_writer_keeps_it() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(".rustain").join("p2p.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let roster = format!(
            r#"{{"agents":{{"hq":{{"pinnedKey":{{"alg":"EdDSA","x":"{KEY}"}}}},"idle":{{"pinnedKey":null}},"bare":{{}}}}}}"#
        );
        std::fs::write(&path, &roster).unwrap();
        let P2pConfigState::Present(peers) = load_workspace_p2p_config(&path) else {
            panic!("a roster with an unpinned alias must still load");
        };
        assert_eq!(peers.len(), 3);
        assert_eq!(
            peers
                .iter()
                .filter(|peer| peer.pinned_identity().is_some())
                .count(),
            1,
            "only the valid pin is an identity"
        );
        // The writer round-trips the unpinned alias untouched.
        let other = PinnedKey::parse(
            "EdDSA",
            "WgImFpAIj_s5ljtP-DQTS5N0crERV19_GVuipT8jau4".to_owned(),
            None,
        )
        .unwrap();
        pin_peer_in_workspace_config(&path, "second", &other).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains(r#""idle": {"#) && text.contains("null"),
            "{text}"
        );
        let P2pConfigState::Present(after) = load_workspace_p2p_config(&path) else {
            panic!("the rewritten roster must load");
        };
        assert_eq!(after.len(), 4);
        // Still strict: a non-null, non-object pinned key is refused.
        for bad in [r#"[]"#, r#""x""#, r#"1"#, r#"true"#] {
            let doc = format!(r#"{{"agents":{{"x":{{"pinnedKey":{bad}}}}}}}"#);
            assert!(
                matches!(
                    parse_workspace_p2p_config(&doc, Path::new("p2p.json")),
                    P2pConfigState::Malformed { .. }
                ),
                "{bad}"
            );
        }
    }

    /// SEC-04: an old roster with group bits and a POSIX ACL is not replaced
    /// (the replacement would drop the ACL); the file stays byte for byte.
    /// Mutant M11 skips that refusal.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_roster_with_group_bits_and_an_acl_is_left_unchanged_not_rewritten() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(".rustain").join("p2p.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"agents":{}}"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let entry = |tag: u16, perm: u16, id: u32| {
            let mut bytes = Vec::new();
            bytes.extend(tag.to_le_bytes());
            bytes.extend(perm.to_le_bytes());
            bytes.extend(id.to_le_bytes());
            bytes
        };
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (0x01, 6, u32::MAX),
            (0x02, 4, 12_345),
            (0x04, 4, u32::MAX),
            (0x10, 4, u32::MAX),
            (0x20, 0, u32::MAX),
        ] {
            acl.extend(entry(tag, perm, id));
        }
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: NUL-terminated strings and a live buffer.
        let set = unsafe {
            libc::setxattr(
                c_path.as_ptr(),
                c"system.posix_acl_access".as_ptr(),
                acl.as_ptr().cast(),
                acl.len(),
                0,
            )
        };
        assert_eq!(
            set,
            0,
            "this filesystem refuses POSIX ACL attributes: {}",
            std::io::Error::last_os_error()
        );
        let key = PinnedKey::parse("EdDSA", KEY.to_owned(), None).unwrap();
        let error = pin_peer_in_workspace_config(&path, "hq", &key).unwrap_err();
        assert!(error.contains("left unchanged"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"{"agents":{}}"#);
        // No half-written temporary file is left behind either.
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_rewrite_keeps_the_read_bits_and_the_group_and_adds_no_write() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(".rustain").join("p2p.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"agents":{}}"#).unwrap();
        for (bits, expected) in [
            (0o640, 0o640),
            (0o644, 0o644),
            (0o666, 0o644),
            (0o600, 0o600),
        ] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(bits)).unwrap();
            let before = std::fs::metadata(&path).unwrap();
            let key = PinnedKey::parse(
                "EdDSA",
                "Er3I-w3X6BYuien3GHWnGU-eTCPXdvxWk3AC5mN_EFo".to_owned(),
                None,
            )
            .unwrap();
            let alias = format!("peer{bits:o}");
            // Re-pinning needs a fresh key per run: remove, then pin again.
            let _ = remove_peer_from_workspace_config(&path, &alias);
            pin_peer_in_workspace_config(&path, &alias, &key).unwrap();
            remove_peer_from_workspace_config(&path, &alias).unwrap();
            let after = std::fs::metadata(&path).unwrap();
            assert_eq!(
                after.permissions().mode() & 0o777,
                expected,
                "from {bits:o}"
            );
            assert_eq!(after.gid(), before.gid(), "the group carries over");
            assert_eq!(after.permissions().mode() & 0o022, 0, "no write added");
        }
    }
}
