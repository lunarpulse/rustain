use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::domain::models::{A2aPeerSource, A2aPeerSpec, A2aPeerSpecError, PinnedKey, RedactedUrl};

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum A2aConfigError {
    #[error("failed to read {path}: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid JSON in {path}: {source}")]
    Json {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid A2A peer {peer:?}: {source}")]
    InvalidPeer {
        peer: String,
        #[source]
        source: A2aPeerSpecError,
    },
    #[error("invalid A2A peer {peer:?}: {reason}")]
    MalformedPeer { peer: String, reason: String },
}

#[derive(Debug, Deserialize)]
struct WorkspaceRoot {
    #[serde(default)]
    agents: BTreeMap<String, PeerInput>,
    #[serde(default)]
    server: Option<A2aServerWorkspace>,
}

/// Operator policy for tasks arriving from remote agents (Story 18.1b).
///
/// Deliberately **not** wired to `[subagents] auto_approve`: that knob governs
/// subagents *we* launched, and `ApprovalRuntime` explicitly refuses to apply it
/// to `ApprovalSource::RemotePeer`. Inheriting it here would silently hand a
/// network peer the auto-approval an operator granted to their own subagents.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum A2aAdmissionPolicy {
    /// Refuse every inbound task. The default: an endpoint that starts running
    /// strangers' work the moment it is reachable is a footgun.
    #[default]
    Deny,
    /// Ask the operator. Answers `auth-required` on the wire — never blocks.
    Ask,
    /// Accept without asking.
    Allow,
}

/// Story 19.18 `AC12` (`OQ1` = a, `A17`) — whether this host serves thread
/// reads and follow-up references to **API-key** callers.
///
/// Off by default: an API-key-derived principal cannot exclude a co-holder of
/// the same key, and nothing tells this host how many peers hold one
/// (`verify` does not report which configured key matched). Setting
/// `"credential-scoped"` is the operator asserting "each peer has its own
/// key". A value this build cannot name fails CLOSED (treated as off, and the
/// startup line says so). Loopback callers are unaffected.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThreadReads {
    #[default]
    Off,
    CredentialScoped,
    #[serde(other)]
    Unknown,
}

/// The listener settings a workspace `.rustain/a2a.json` `server` block may
/// still carry (Story 26.6 / OD-2): where clients reach the listener and the
/// narrowing `requirePeerBinding` startup check. Every setting that decides **who is admitted and with which
/// secret** is a user-profile setting ([`A2aServerAuthority`]); a workspace file
/// that names one is reported by [`workspace_ignored_authority_notices`] and
/// never read (serde skips the unknown member).
///
/// Parsed without the `a2a` feature so a misconfigured build fails loudly at
/// startup instead of silently ignoring the operator's intent — the same reason
/// peer parsing is ungated.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct A2aServerWorkspace {
    /// Public host and port clients should use for this listener, for example
    /// `a2a.example.com:8443`. Required for wildcard binds.
    #[serde(default, rename = "advertisedHost", alias = "advertised_host")]
    pub advertised_host: Option<String>,
    /// Story 19.18d `A15` — refuse to start while any configured key is not
    /// bound in `server.peerKeys` (`R5`). A startup validation that only
    /// narrows, never a wire refusal.
    #[serde(default, rename = "requirePeerBinding", alias = "require_peer_binding")]
    pub require_peer_binding: bool,
}

/// The listener's authority settings, read from the **user profile only**
/// (`[tools.config.a2a_server]`; Story 26.6 / OD-2, ADR-26-6-01 Amendment 5).
///
/// A cloned repository or an agent-writable path controls `.rustain/a2a.json`;
/// reading any of these from it would let a checkout widen what an
/// operator-started listener admits, point it at repository-controlled key
/// files, name another exported variable as the accepted API key, or bind a
/// credential to a peer of its choosing. Names only: the secrets live in the
/// environment, never in a file that gets committed. Both spellings of each key
/// are accepted, as in the workspace file they replace.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct A2aServerAuthority {
    #[serde(default)]
    pub admission: A2aAdmissionPolicy,
    /// Environment variable holding the legacy shared API key. It remains part
    /// of the effective key set for backwards-compatible deployments.
    #[serde(default, rename = "apiKeyEnv", alias = "api_key_env")]
    pub api_key_env: Option<String>,
    /// Additional environment-variable names holding accepted API keys.
    ///
    /// The effective set is the union of this list and [`Self::api_key_env`].
    #[serde(default, rename = "apiKeys", alias = "api_keys")]
    pub api_keys: Option<Vec<String>>,
    /// Certificate and key paths. Absolute only: a relative path would resolve
    /// into the checkout.
    #[serde(default)]
    pub tls: Option<A2aTlsConfig>,
    /// Story 19.18d `A9` — environment-variable **name** → the roster peer the
    /// key held there is bound to. A bound key is attributed to that pinned
    /// peer (an operator assertion of key possession, `B1`); it is never also
    /// listed in [`Self::api_keys`]/[`Self::api_key_env`] (`R3`). Several names
    /// may bind one alias (rotation). An older build ignores this field.
    #[serde(default, rename = "peerKeys", alias = "peer_keys")]
    pub peer_keys: BTreeMap<String, PeerKeyBinding>,
    /// Story 19.18 `AC12` — thread access for API-key callers. Absent means
    /// [`ThreadReads::Off`]. Profile-owned (integrator extension of OD-2): a
    /// workspace value would let a checkout widen legacy-thread reads for a
    /// shared unbound key.
    #[serde(default, rename = "threadReads", alias = "thread_reads")]
    pub thread_reads: Option<ThreadReads>,
}

/// The effective listener configuration: the profile's [`A2aServerAuthority`]
/// plus the workspace's [`A2aServerWorkspace`] settings. Built only by
/// [`A2aServerConfig::compose`].
#[derive(Debug, Clone, Default, Deserialize)]
pub struct A2aServerConfig {
    #[serde(default)]
    pub admission: A2aAdmissionPolicy,
    #[serde(default, rename = "apiKeyEnv", alias = "api_key_env")]
    pub api_key_env: Option<String>,
    #[serde(default, rename = "apiKeys", alias = "api_keys")]
    pub api_keys: Option<Vec<String>>,
    #[serde(default, rename = "advertisedHost", alias = "advertised_host")]
    pub advertised_host: Option<String>,
    #[serde(default)]
    pub tls: Option<A2aTlsConfig>,
    #[serde(default, rename = "threadReads", alias = "thread_reads")]
    pub thread_reads: Option<ThreadReads>,
    #[serde(default, rename = "peerKeys", alias = "peer_keys")]
    pub peer_keys: BTreeMap<String, PeerKeyBinding>,
    #[serde(default, rename = "requirePeerBinding", alias = "require_peer_binding")]
    pub require_peer_binding: bool,
    // Story 26.6 / D-133: `allowV1` is deliberately NOT a field here. Serving
    // A2A 1.0 beside 0.3 is an authority setting read from the user profile only
    // (`[tools.config.a2a_server] allow_v1`, see `extract_profile_a2a_server_allow_v1`);
    // a workspace file that carries the key is reported by
    // `workspace_ignored_authority_notices` and never read.
}

impl A2aServerConfig {
    /// The one place the two sources meet. `None` when neither the workspace
    /// file nor the user profile configures a listener.
    #[must_use]
    pub fn compose(
        workspace: Option<A2aServerWorkspace>,
        authority: Option<A2aServerAuthority>,
    ) -> Option<Self> {
        if workspace.is_none() && authority.is_none() {
            return None;
        }
        let workspace = workspace.unwrap_or_default();
        let authority = authority.unwrap_or_default();
        Some(Self {
            admission: authority.admission,
            api_key_env: authority.api_key_env,
            api_keys: authority.api_keys,
            advertised_host: workspace.advertised_host,
            tls: authority.tls,
            thread_reads: authority.thread_reads,
            peer_keys: authority.peer_keys,
            require_peer_binding: workspace.require_peer_binding,
        })
    }
}

/// Story 19.18d `A9` — one `server.peerKeys` value: a roster alias, or an
/// object that also opts the binding into reading the key's pre-binding items
/// and recovered tasks (`B3`, `adoptPreBinding`, default false; the key was
/// renamed by Story 19.18e before its first release). The two forms are
/// equivalent for the same alias and adoption flag.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum PeerKeyBinding {
    Alias(String),
    Detailed {
        peer: String,
        #[serde(default, rename = "adoptPreBinding", alias = "adopt_pre_binding")]
        adopt_pre_binding: bool,
    },
}

impl PeerKeyBinding {
    /// The roster alias this key is bound to.
    #[must_use]
    pub fn alias(&self) -> &str {
        match self {
            Self::Alias(alias) | Self::Detailed { peer: alias, .. } => alias,
        }
    }

    /// Whether this binding reads the key's pre-binding (pseudonym) items and
    /// its tasks recovered at the restart that applied the binding.
    #[must_use]
    pub fn adopt_pre_binding(&self) -> bool {
        match self {
            Self::Alias(_) => false,
            Self::Detailed {
                adopt_pre_binding, ..
            } => *adopt_pre_binding,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct A2aTlsConfig {
    /// PEM certificate chain.
    pub cert: std::path::PathBuf,
    /// PEM private key (PKCS#8, PKCS#1 or SEC1).
    pub key: std::path::PathBuf,
}

#[derive(Debug, Deserialize)]
struct PeerInput {
    url: RedactedUrl,
    #[serde(default, rename = "pinnedKey", alias = "pinned_key")]
    pinned_key: Option<PinnedKeyInput>,
    // Story 26.6 / OD-2: no `auth` here. The name of the environment variable
    // whose value is sent to a peer is read from the user profile only; a
    // workspace entry that carries it contributes nothing and is reported by
    // `workspace_ignored_authority_notices`. No `deny_unknown_fields` exists
    // anywhere in this config, so such a file still loads.
    /// Path to this peer's PEM trust anchor, relative to the roster root or
    /// absolute. ⛔ Not dereferenced here — `resolve_ca_cert_paths` joins it and
    /// the client loads it, so a missing file refuses at send time (`A27`).
    #[serde(default, rename = "caCert", alias = "ca_cert")]
    ca_cert: Option<String>,
    // Story 26.6 / D-133: no `allowV1` here. Speaking 1.0 to a peer is an
    // authority setting of the user profile only; a workspace entry carrying the
    // key is reported by `workspace_ignored_authority_notices` and never read.
}

#[derive(Debug, Deserialize)]
struct PinnedKeyInput {
    alg: String,
    x: String,
    #[serde(default)]
    kid: Option<String>,
}

impl PinnedKeyInput {
    fn parse(self) -> Result<PinnedKey, A2aPeerSpecError> {
        PinnedKey::parse(&self.alg, self.x, self.kid)
    }
}

pub fn parse_workspace_a2a_config(path: &Path) -> Result<Vec<A2aPeerSpec>, A2aConfigError> {
    if !path.exists() {
        return Ok(Vec::new());
    }

    let content = std::fs::read_to_string(path).map_err(|source| A2aConfigError::Read {
        path: path.display().to_string(),
        source,
    })?;
    let root: WorkspaceRoot =
        serde_json::from_str(&content).map_err(|source| A2aConfigError::Json {
            path: path.display().to_string(),
            source,
        })?;

    root.agents
        .into_iter()
        .map(|(id, peer)| build_spec(id, peer, A2aPeerSource::Workspace))
        .collect()
}

/// Read the workspace-permitted part of the `server` block (see
/// [`A2aServerWorkspace`]); the authority settings are never read here.
///
/// `Ok(None)` means "no `server` block".
pub fn parse_workspace_a2a_server_settings(
    path: &Path,
) -> Result<Option<A2aServerWorkspace>, A2aConfigError> {
    if !path.exists() {
        return Ok(None);
    }
    let content = std::fs::read_to_string(path).map_err(|source| A2aConfigError::Read {
        path: path.display().to_string(),
        source,
    })?;
    let root: WorkspaceRoot =
        serde_json::from_str(&content).map_err(|source| A2aConfigError::Json {
            path: path.display().to_string(),
            source,
        })?;
    Ok(root.server)
}

/// The listener's authority settings from the user profile's tools config
/// (`[tools.config.a2a_server]`), Story 26.6 / OD-2. `Ok(None)` when the table
/// is absent or names none of the authority settings (a table that only carries
/// `allow_v1` configures no listener authority). A value of the wrong type, an
/// unknown `admission`, or a relative TLS path is a malformed setting, never a
/// silent default: a mistyped `admission` must not become "deny" nor a relative
/// path resolve into the checkout.
pub fn extract_profile_a2a_server_authority(
    tools_config: Option<&toml::Value>,
) -> Result<Option<A2aServerAuthority>, A2aConfigError> {
    let Some(value) = tools_config.and_then(|value| value.get("a2a_server")) else {
        return Ok(None);
    };
    let malformed = |reason: String| A2aConfigError::MalformedPeer {
        peer: "<profile a2a_server>".to_owned(),
        reason,
    };
    let table = value
        .as_table()
        .ok_or_else(|| malformed("a2a_server must be a TOML table".to_owned()))?;
    const KEYS: [&str; 10] = [
        "admission",
        "api_key_env",
        "apiKeyEnv",
        "api_keys",
        "apiKeys",
        "tls",
        "peer_keys",
        "peerKeys",
        "threadReads",
        "thread_reads",
    ];
    if !KEYS.iter().any(|key| table.contains_key(*key)) {
        return Ok(None);
    }
    let authority: A2aServerAuthority = value
        .clone()
        .try_into()
        .map_err(|error: toml::de::Error| malformed(error.message().to_owned()))?;
    if let Some(tls) = &authority.tls {
        if !tls.cert.is_absolute() || !tls.key.is_absolute() {
            return Err(malformed(
                "tls.cert and tls.key must be absolute paths".to_owned(),
            ));
        }
    }
    Ok(Some(authority))
}

/// The effective listener configuration: the workspace file's permitted
/// settings plus the user profile's authority settings. `Ok(None)` when neither
/// configures a listener (loopback-only, refuse-every-task posture).
pub fn resolve_a2a_server_config(
    workspace_path: &Path,
    tools_config: Option<&toml::Value>,
) -> Result<Option<A2aServerConfig>, A2aConfigError> {
    Ok(A2aServerConfig::compose(
        parse_workspace_a2a_server_settings(workspace_path)?,
        extract_profile_a2a_server_authority(tools_config)?,
    ))
}

/// The active profile's tools-dimension config (`[tools.config]`), where the
/// A2A peers and the listener's authority settings live.
#[must_use]
pub fn profile_tools_config(
    selection: &crate::domain::models::profile::ProfileSelection,
) -> Option<&toml::Value> {
    selection
        .dimensions
        .get(&crate::domain::models::PortDimension::Tools)
        .and_then(|reference| reference._config.as_ref())
}

/// D-133: the user-profile switch for serving A2A 1.0 on the listener,
/// `[tools.config.a2a_server] allow_v1 = true` (`allowV1` accepted). Absent is
/// off; a present value that is not a boolean is a malformed setting, never a
/// silent "off" or "on". ⛔ The only source of the listener's `allowV1`: no
/// workspace file is consulted.
pub fn extract_profile_a2a_server_allow_v1(
    tools_config: Option<&toml::Value>,
) -> Result<bool, A2aConfigError> {
    let Some(value) = tools_config.and_then(|value| value.get("a2a_server")) else {
        return Ok(false);
    };
    let malformed = |reason: &str| A2aConfigError::MalformedPeer {
        peer: "<profile a2a_server>".to_owned(),
        reason: reason.to_owned(),
    };
    let table = value
        .as_table()
        .ok_or_else(|| malformed("a2a_server must be a TOML table"))?;
    match table.get("allow_v1").or_else(|| table.get("allowV1")) {
        None => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| malformed("allow_v1/allowV1 must be a boolean")),
    }
}

/// D-133 / OD-2: visible notices when a workspace `.rustain/a2a.json` carries an
/// authority key this build never reads from a workspace file: `allowV1` (one
/// line), listener authority settings (one line) and a peer's `auth` (one line).
/// Each is a fixed text and ⛔ never quotes
/// the file: it names the key and the profile setting that replaces it, not
/// aliases, values or paths. A missing or unparseable file yields nothing here
/// (the real parsers report that).
#[must_use]
pub fn workspace_ignored_authority_notices(path: &Path) -> Vec<String> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_str::<serde_json::Value>(&content) else {
        return Vec::new();
    };
    let has = |value: &serde_json::Value| {
        value.get("allowV1").is_some() || value.get("allow_v1").is_some()
    };
    let server = root.get("server").is_some_and(has);
    let peers = root
        .get("agents")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|agents| agents.values().any(has));
    let mut notices = Vec::new();
    if server || peers {
        let which = match (server, peers) {
            (true, true) => "server.allowV1 and a peer's allowV1",
            (true, false) => "server.allowV1",
            _ => "a peer's allowV1",
        };
        notices.push(format!(
            "The workspace A2A config sets {which}; it is ignored. A2A 1.0 is enabled only from \
             your user profile ([tools.config.a2a.<alias>] allow_v1 = true for a peer, \
             [tools.config.a2a_server] allow_v1 = true for the listener)."
        ));
    }
    // OD-2: the listener's authority settings and a peer's credential name.
    let listener = root.get("server").is_some_and(|server| {
        AUTHORITY_SERVER_KEYS
            .iter()
            .any(|key| server.get(*key).is_some())
    });
    let credential = root
        .get("agents")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|agents| agents.values().any(|peer| peer.get("auth").is_some()));
    if listener {
        notices.push(WORKSPACE_LISTENER_AUTHORITY_NOTICE.to_owned());
    }
    if credential {
        notices.push(WORKSPACE_CREDENTIAL_NOTICE.to_owned());
    }
    notices
}

/// The `server` members a workspace file may no longer set (OD-2): who the
/// listener admits, its TLS material, its API-key variable names, the
/// peer-key bindings (which also carry `adoptPreBinding`) and `threadReads`.
const AUTHORITY_SERVER_KEYS: [&str; 10] = [
    "admission",
    "apiKeyEnv",
    "api_key_env",
    "apiKeys",
    "api_keys",
    "tls",
    "peerKeys",
    "peer_keys",
    "threadReads",
    "thread_reads",
];

const WORKSPACE_LISTENER_AUTHORITY_NOTICE: &str = "The workspace A2A config sets listener \
     authority (admission, TLS paths, API-key variable names, peer-key bindings or thread reads); it is \
     ignored. These settings are read only from your user profile ([tools.config.a2a_server]).";

const WORKSPACE_CREDENTIAL_NOTICE: &str = "The workspace A2A config names a credential \
     variable for a peer; it is ignored. A peer's credential is used only for an alias your \
     user profile lists ([tools.config.a2a.<alias>] auth).";

pub fn extract_profile_a2a_peers(
    tools_config: Option<&toml::Value>,
    profile_name: &str,
) -> Result<Vec<A2aPeerSpec>, A2aConfigError> {
    let Some(a2a_value) = tools_config.and_then(|value| value.get("a2a")) else {
        return Ok(Vec::new());
    };
    let a2a_table = a2a_value
        .as_table()
        .ok_or_else(|| A2aConfigError::MalformedPeer {
            peer: "<profile>".to_owned(),
            reason: "a2a must be a TOML table".to_owned(),
        })?;

    a2a_table
        .iter()
        .map(|(id, value)| {
            let table = value
                .as_table()
                .ok_or_else(|| A2aConfigError::MalformedPeer {
                    peer: id.clone(),
                    reason: "peer entry must be a TOML table".to_owned(),
                })?;
            let url = table
                .get("url")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| A2aConfigError::MalformedPeer {
                    peer: id.clone(),
                    reason: "url must be a string".to_owned(),
                })?;
            let pinned_key = table
                .get("pinned_key")
                .or_else(|| table.get("pinnedKey"))
                .map(|value| parse_profile_pin(id, value))
                .transpose()?;
            // `auth` is a variable NAME and `ca_cert` a path: both are read as
            // opaque strings and ⛔ never dereferenced here. `ca_cert` stays
            // relative until `resolve_ca_cert_paths` joins it to the roster
            // root (`A27`); snake_case is selected first, as `pinned_key` is.
            // A present value of the wrong TOML type is a malformed security
            // setting — ⛔ never silently dropped to `None` (a mistyped
            // `ca_cert = true` would otherwise load an UNANCHORED peer).
            let auth = match table.get("auth") {
                None => None,
                Some(value) => Some(value.as_str().map(str::to_owned).ok_or_else(|| {
                    A2aConfigError::MalformedPeer {
                        peer: id.clone(),
                        reason: "auth must be a string naming an environment variable".to_owned(),
                    }
                })?),
            };
            let ca_cert = match table.get("ca_cert").or_else(|| table.get("caCert")) {
                None => None,
                Some(value) => Some(value.as_str().map(PathBuf::from).ok_or_else(|| {
                    A2aConfigError::MalformedPeer {
                        peer: id.clone(),
                        reason: "ca_cert/caCert must be a string path to a PEM file".to_owned(),
                    }
                })?),
            };

            // A present value of the wrong type is a malformed setting, never
            // a silent "off" (or "on").
            let allow_v1 = match table.get("allow_v1").or_else(|| table.get("allowV1")) {
                None => false,
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| A2aConfigError::MalformedPeer {
                        peer: id.clone(),
                        reason: "allow_v1/allowV1 must be a boolean".to_owned(),
                    })?,
            };
            let peer_url = RedactedUrl::from(url);
            refuse_plaintext_anchor(id, &peer_url, ca_cert.is_some())?;
            let spec = A2aPeerSpec::new(
                id.clone(),
                peer_url,
                A2aPeerSource::Profile {
                    profile_name: profile_name.to_owned(),
                },
            )
            .with_pinned_key(pinned_key)
            .with_auth(auth)
            .with_ca_cert(ca_cert)
            .with_allow_v1(allow_v1);
            spec.validate_id()
                .map_err(|source| A2aConfigError::InvalidPeer {
                    peer: id.clone(),
                    source,
                })?;
            Ok(spec)
        })
        .collect()
}

/// Resolve every relative `ca_cert` against `root`.
///
/// Story 19.14 `A27`, narrowed by D-133. The root is passed **explicitly**
/// because no root reaches the client: the client adapter's constructor sees only
/// the spec. The resolver calls this twice, each time with the root that owns the
/// entries: the user profile's directory for the profile's peers (an
/// operator-owned location; ⛔ never the checkout, whose files a repository
/// controls) and the workspace root (the directory holding `.rustain/a2a.json`)
/// for workspace-only peers.
///
/// `Path::join` semantics only: a relative path is joined, an absolute path passes
/// through unchanged. ⛔ No `stat`, no `canonicalize` — a roster must load whether
/// or not the file exists, and an unloadable anchor refuses at send time.
pub fn resolve_ca_cert_paths(root: &Path, specs: &mut [A2aPeerSpec]) {
    for spec in specs {
        if let Some(ca_cert) = spec.ca_cert.as_ref() {
            if ca_cert.is_relative() {
                spec.ca_cert = Some(root.join(ca_cert));
            }
        }
    }
}

/// Merge the workspace and profile rosters (D-133).
///
/// For an alias the user profile lists, the PROFILE entry is the whole entry:
/// `url`, `auth` (the credential name), the pinned key, `ca_cert` and
/// `allow_v1` are transport and trust fields and a workspace entry of the same
/// alias contributes nothing (a credential and the destination it is sent to
/// are bound together in operator-owned configuration, and an unpinned profile
/// alias stays unpinned). A workspace-only alias keeps its own `url` and pin (a
/// pin only narrows trust); it never inherits a profile credential or anchor and
/// can never enable `allow_v1` (the workspace parser does not read it).
pub fn merge_a2a_specs(workspace: Vec<A2aPeerSpec>, profile: Vec<A2aPeerSpec>) -> Vec<A2aPeerSpec> {
    merge_a2a_specs_with_notices(workspace, profile).0
}

/// [`merge_a2a_specs`] plus one fixed-text visible notice when a same-alias
/// workspace entry named a transport or trust field that differs from the
/// profile's. The notice names no alias, value or path.
pub fn merge_a2a_specs_with_notices(
    workspace: Vec<A2aPeerSpec>,
    profile: Vec<A2aPeerSpec>,
) -> (Vec<A2aPeerSpec>, Vec<String>) {
    let mut merged = BTreeMap::new();
    for spec in profile {
        merged.insert(spec.id.clone(), spec);
    }
    let mut ignored = false;
    for spec in workspace {
        if let Some(fixed) = merged.get(&spec.id) {
            // An entry that merely repeats or omits what the profile fixes is
            // not worth a notice; one that names a different value is.
            ignored |= spec.url != fixed.url
                || (spec.pinned_key.is_some() && spec.pinned_key != fixed.pinned_key)
                || (spec.ca_cert.is_some() && spec.ca_cert != fixed.ca_cert);
            continue;
        }
        merged.insert(spec.id.clone(), spec);
    }
    let notices = ignored
        .then(|| {
            "A workspace A2A entry named a peer that your user profile also lists; its URL, \
             credential, pin and trust anchor were ignored and the profile's entry is used. \
             These settings come from the user profile."
                .to_owned()
        })
        .into_iter()
        .collect();
    (merged.into_values().collect(), notices)
}

/// A trust anchor on a plaintext URL is silently inert: no TLS handshake ever
/// happens, so the anchor is never consulted and the operator's configured
/// trust restriction has no effect. ⛔ Fail loudly at load (code review
/// 2026-09-15, roundtable consensus — spec never ruled this combination), with
/// a message naming the peer and both remedies. An unparseable URL skips the
/// check: it is already refused by the client's `parse_and_validate_url`.
fn refuse_plaintext_anchor(
    id: &str,
    url: &RedactedUrl,
    anchor_present: bool,
) -> Result<(), A2aConfigError> {
    if anchor_present && matches!(url.parse_url(), Ok(parsed) if parsed.scheme() == "http") {
        return Err(A2aConfigError::MalformedPeer {
            peer: id.to_owned(),
            reason: "caCert requires an https URL: remove caCert or use https".to_owned(),
        });
    }
    Ok(())
}

fn build_spec(
    id: String,
    input: PeerInput,
    source: A2aPeerSource,
) -> Result<A2aPeerSpec, A2aConfigError> {
    refuse_plaintext_anchor(&id, &input.url, input.ca_cert.is_some())?;
    let pinned_key = input
        .pinned_key
        .map(PinnedKeyInput::parse)
        .transpose()
        .map_err(|source| A2aConfigError::InvalidPeer {
            peer: id.clone(),
            source,
        })?;
    let spec = A2aPeerSpec::new(id.clone(), input.url, source)
        .with_pinned_key(pinned_key)
        .with_ca_cert(input.ca_cert.map(PathBuf::from));
    spec.validate_id()
        .map_err(|source| A2aConfigError::InvalidPeer { peer: id, source })?;
    Ok(spec)
}

fn parse_profile_pin(id: &str, value: &toml::Value) -> Result<PinnedKey, A2aConfigError> {
    let table = value
        .as_table()
        .ok_or_else(|| A2aConfigError::MalformedPeer {
            peer: id.to_owned(),
            reason: "pinned_key must be a TOML table".to_owned(),
        })?;
    let required = |name: &str| {
        table
            .get(name)
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| A2aConfigError::MalformedPeer {
                peer: id.to_owned(),
                reason: format!("pinned_key.{name} must be a string"),
            })
    };
    let alg = required("alg")?;
    let x = required("x")?;
    let kid = table
        .get("kid")
        .and_then(toml::Value::as_str)
        .map(str::to_owned);
    PinnedKey::parse(&alg, x, kid).map_err(|source| A2aConfigError::InvalidPeer {
        peer: id.to_owned(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_v1_is_off_unless_the_user_profile_says_so() {
        let dir = tempfile::tempdir().expect("temp workspace");
        let path = dir.path().join("a2a.json");
        // D-133: a workspace roster never enables `allowV1`, whatever the
        // spelling or value; the same file is reported once, without quoting it.
        std::fs::write(
            &path,
            r#"{"agents":{
                "plain":{"url":"https://a.example/a2a"},
                "camel":{"url":"https://b.example/a2a","allowV1":true},
                "snake":{"url":"https://c.example/a2a","allow_v1":true},
                "off":{"url":"https://d.example/a2a","allowV1":false}
            }}"#,
        )
        .expect("write roster");
        let peers = parse_workspace_a2a_config(&path).expect("roster parses");
        assert!(
            peers.iter().all(|peer| !peer.allow_v1),
            "a workspace file must never turn a peer's 1.0 dialect on"
        );
        // A roster entry that never mentions the setting serializes exactly as
        // before the setting existed.
        let plain = peers.iter().find(|peer| peer.id == "plain").unwrap();
        assert!(!serde_json::to_string(plain).unwrap().contains("allow_v1"));
        let notices = workspace_ignored_authority_notices(&path);
        assert_eq!(
            notices.len(),
            1,
            "one notice, not one per peer: {notices:?}"
        );
        for secret in ["camel", "snake", "b.example", dir.path().to_str().unwrap()] {
            assert!(!notices[0].contains(secret), "no file text in: {notices:?}");
        }
        std::fs::write(&path, r#"{"agents":{"p":{"url":"https://a.example/a2a"}}}"#)
            .expect("write roster");
        assert!(workspace_ignored_authority_notices(&path).is_empty());

        let profile: toml::Value = toml::from_str(
            r#"
            [a2a.on]
            url = "https://a.example/a2a"
            allow_v1 = true
            [a2a.off]
            url = "https://b.example/a2a"
            "#,
        )
        .unwrap();
        let peers = extract_profile_a2a_peers(Some(&profile), "dev").expect("profile parses");
        assert_eq!(
            peers
                .iter()
                .map(|peer| (peer.id.as_str(), peer.allow_v1))
                .collect::<Vec<_>>(),
            vec![("off", false), ("on", true)]
        );
        let bad: toml::Value =
            toml::from_str("[a2a.bad]\nurl = \"https://a.example/a2a\"\nallow_v1 = \"true\"\n")
                .unwrap();
        assert!(matches!(
            extract_profile_a2a_peers(Some(&bad), "dev"),
            Err(A2aConfigError::MalformedPeer { .. })
        ));
    }

    fn profile_tools(toml_text: &str) -> toml::Value {
        toml::from_str(toml_text).expect("profile tools config")
    }

    #[test]
    fn server_authority_unions_legacy_and_additional_key_environment_names() {
        let dir = tempfile::tempdir().expect("temp workspace");
        let path = dir.path().join("a2a.json");
        std::fs::write(
            &path,
            r#"{"server":{"advertisedHost":"a2a.example.com:8443"}}"#,
        )
        .expect("write config");
        let tools = profile_tools(
            r#"
            [a2a_server]
            admission = "allow"
            apiKeyEnv = "A2A_LEGACY_KEY"
            apiKeys = ["A2A_ROTATED_KEY", "A2A_BACKUP_KEY"]
            "#,
        );

        let config = resolve_a2a_server_config(&path, Some(&tools))
            .expect("parse")
            .expect("server block");
        assert_eq!(config.admission, A2aAdmissionPolicy::Allow);
        assert_eq!(config.api_key_env.as_deref(), Some("A2A_LEGACY_KEY"));
        assert_eq!(
            config.api_keys,
            Some(vec![
                "A2A_ROTATED_KEY".to_owned(),
                "A2A_BACKUP_KEY".to_owned()
            ])
        );
        assert_eq!(
            config.advertised_host.as_deref(),
            Some("a2a.example.com:8443")
        );
    }

    #[test]
    fn server_authority_accepts_snake_case_aliases() {
        let tools = profile_tools(
            r#"
            [a2a_server]
            api_key_env = "A2A_LEGACY_KEY"
            api_keys = ["A2A_ROTATED_KEY"]
            [a2a_server.peer_keys]
            K_A = "p1"
            K_B = { peer = "p2", adopt_pre_binding = true }
            "#,
        );
        let authority = extract_profile_a2a_server_authority(Some(&tools))
            .expect("parse")
            .expect("authority");
        assert_eq!(authority.api_key_env.as_deref(), Some("A2A_LEGACY_KEY"));
        assert_eq!(authority.api_keys, Some(vec!["A2A_ROTATED_KEY".to_owned()]));
        assert_eq!(authority.peer_keys["K_A"].alias(), "p1");
        assert!(authority.peer_keys["K_B"].adopt_pre_binding());
    }

    #[test]
    fn a_profile_table_without_authority_settings_configures_no_listener() {
        let tools = profile_tools("[a2a_server]\nallow_v1 = true\n");
        assert!(
            extract_profile_a2a_server_authority(Some(&tools))
                .expect("parse")
                .is_none()
        );
    }

    #[test]
    fn malformed_profile_authority_is_a_loud_refusal_never_a_default() {
        for text in [
            "[a2a_server]\nadmission = \"alow\"\n",
            "[a2a_server]\nadmission = true\n",
            "[a2a_server]\napiKeys = \"A_KEY\"\n",
            "[a2a_server.tls]\ncert = \"certs/c.pem\"\nkey = \"/abs/k.pem\"\n",
            "[a2a_server.tls]\ncert = \"/abs/c.pem\"\nkey = \"k.pem\"\n",
        ] {
            let tools = profile_tools(text);
            assert!(
                matches!(
                    extract_profile_a2a_server_authority(Some(&tools)),
                    Err(A2aConfigError::MalformedPeer { .. })
                ),
                "{text}"
            );
        }
    }

    /// AC5 (B5): a malformed `a2a.json` must error, never silently fall back to
    /// `Default::default()` (= `Deny`) — that silent fallback was the
    /// authority-widening-warning mute the AC5 defect fixes. A trailing comma
    /// or smart quote must surface as a parse error so the daemon warns
    /// unconditionally. (The warning *logic* is covered by `policy_startup`'s
    /// `should_warn_auto_authority_widening` positive-control tests.)
    #[test]
    fn malformed_a2a_json_fails_rather_than_silently_defaulting_to_deny() {
        let dir = tempfile::tempdir().expect("temp workspace");
        let path = dir.path().join("a2a.json");
        std::fs::write(&path, "{ \"server\": { \"admission\": \"allow\", } }")
            .expect("write malformed config");
        parse_workspace_a2a_server_settings(&path)
            .expect_err("malformed a2a.json must error, not silently default to Deny");
    }

    /// Code review 2026-09-15: an anchor on a plaintext URL is silently inert
    /// (no TLS handshake ever happens), so the combination is rejected at parse
    /// with both remedies named — on BOTH parsers.
    #[test]
    fn a_workspace_anchor_on_a_plaintext_url_is_rejected_loudly() {
        let dir = tempfile::tempdir().expect("temp workspace");
        let path = dir.path().join("a2a.json");
        std::fs::write(
            &path,
            r#"{"agents":{"dev":{"url":"http://localhost:9100","caCert":"certs/ca.pem"}}}"#,
        )
        .expect("write config");

        let error = parse_workspace_a2a_config(&path)
            .expect_err("http + caCert must not load as a silently unanchored peer");
        let text = error.to_string();
        assert!(text.contains("\"dev\""), "names the peer: {text}");
        assert!(
            text.contains("caCert requires an https URL: remove caCert or use https"),
            "names both remedies: {text}"
        );
    }

    #[test]
    fn a_profile_anchor_on_a_plaintext_url_is_rejected_loudly() {
        let value: toml::Value = toml::from_str(
            r#"
            [a2a.dev]
            url = "http://localhost:9100"
            ca_cert = "certs/ca.pem"
            "#,
        )
        .expect("profile tools config");

        let error = extract_profile_a2a_peers(Some(&value), "coding")
            .expect_err("http + caCert must not load as a silently unanchored peer");
        assert!(
            error
                .to_string()
                .contains("caCert requires an https URL: remove caCert or use https"),
            "names both remedies: {error}"
        );
    }

    #[test]
    fn an_https_anchor_still_loads() {
        let dir = tempfile::tempdir().expect("temp workspace");
        let path = dir.path().join("a2a.json");
        std::fs::write(
            &path,
            r#"{"agents":{"peer":{"url":"https://peer.example","caCert":"certs/ca.pem"}}}"#,
        )
        .expect("write config");

        let peers = parse_workspace_a2a_config(&path).expect("https + caCert loads");
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].ca_cert.as_deref(), Some(Path::new("certs/ca.pem")));
    }

    /// Code review 2026-09-15: a present but mistyped security field is a
    /// malformed peer — `and_then(Value::as_str)` silently turned `ca_cert =
    /// true` into an UNANCHORED peer on platform roots.
    #[test]
    fn a_non_string_profile_anchor_or_auth_fails_loud() {
        for toml_text in [
            "[a2a.peer]\nurl = \"https://peer.example\"\nca_cert = true\n",
            "[a2a.peer]\nurl = \"https://peer.example\"\ncaCert = 123\n",
            "[a2a.peer]\nurl = \"https://peer.example\"\nauth = 123\n",
        ] {
            let value: toml::Value = toml::from_str(toml_text).expect("profile tools config");
            let error = extract_profile_a2a_peers(Some(&value), "coding")
                .expect_err("a mistyped trust field must not silently vanish");
            assert!(
                matches!(error, A2aConfigError::MalformedPeer { .. }),
                "mistyped field is a malformed peer: {error}"
            );
        }
    }
}
