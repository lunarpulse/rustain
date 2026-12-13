//! Layered configuration loader.
//!
//! Resolves `AppConfig` from a stack of layered providers using `figment`
//! (Epic 7 retro AI-7.2 / Path A). Field-level merge is the binding behavior
//! per Epic 8 Story 8.1 AC — adding `[pricing."my-model"]` in a user file
//! ADDS to the default pricing catalog instead of REPLACING it. The same
//! holds for `[provider.X]` and `[router.step_tiers]`.
//!
//! Layer order (later layers override earlier layers at the key level):
//!
//! 0. **`-c` overrides** — dynamic CLI key/value overrides (Story 13.6)
//! 1. **CLI flags** — `CliOverrides` from `Cli` struct (Story 8.1 AC-2)
//! 2. **Environment variables** — `RUSTAIN_*` prefixed env vars (Story 8.1 AC-3)
//! 3. **Local override** — `{workspace}/.claude/rustain-settings.json` (Story 8.1 AC-4)
//! 4. **Workspace config** — `<cwd>/.rustain/config.toml` if present
//! 5. **User-global config** — `~/.config/rustain/config.toml` if present
//! 6. **Active profile defaults** — via `ProfileResolver` (Story 8.2; no-op until then)
//! 7. **Built-in defaults** — `AppConfig::default()` serialized into the merge chain

#[cfg(test)]
use std::path::Path;

use figment::Figment;
use figment::providers::{Env, Serialized};
#[cfg(test)]
use figment::providers::{Format, Json, Toml};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::adapters::cli::commands::Cli;
use crate::domain::errors::{ConfigError, DomainError};
use crate::domain::models::AppConfig;
use crate::domain::ports::ProfileResolver;

pub const CONFIG_OVERRIDE_PRIORITY: u8 = 0;
pub const CLI_FLAGS_PRIORITY: u8 = 1;
pub const ENV_VARS_PRIORITY: u8 = 2;
pub const LOCAL_OVERRIDE_PRIORITY: u8 = 3;
pub const WORKSPACE_CONFIG_PRIORITY: u8 = 4;
pub const USER_GLOBAL_CONFIG_PRIORITY: u8 = 5;
pub const ACTIVE_PROFILE_PRIORITY: u8 = 6;
pub const BUILT_IN_DEFAULTS_PRIORITY: u8 = 7;

pub const KNOWN_TOP_LEVEL_FIELDS: &[&str] = &[
    "model",
    "active_profile",
    "log_level",
    "log_max_size_mb",
    "log_retain_count",
    "snapshot_retention_count",
    "skills",
    "runtime",
    "default_plan_mode",
    "provider",
    "mouse",
    "tool_progress",
    "router",
    "pricing",
    "budget",
    "tools",
    "assembler",
    "skill_exposure",
    "sandbox",
    "search",
    "plan",
    "subagents",
    "daemon",
    "fanout_spawn_gate_threshold",
    "notifications",
    "markdown",
    "onboarding",
    "failover",
    "channel_approvals",
    "tool_output",
    "effort",
    "models",
];

/// Top-level keys whose settings were retired: old files and `-c` overrides that still carry
/// them stay valid, are ignored by the loader and raise no unknown-key warning (21-7 RU-21-7-7:
/// `layout.density_mode` and `layout.auto_panels` went with the density model).
const RETIRED_TOP_LEVEL_FIELDS: &[&str] = &["layout"];

const CREDENTIAL_PATH_SEGMENTS: &[&str] = &[
    "api_key_env",
    "api_key",
    "secret",
    "token",
    "credential",
    "password",
];
const CREDENTIAL_TOP_LEVEL: &[&str] = &["auth"];

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("{message}")]
pub struct ConfigOverrideError {
    message: String,
}

impl ConfigOverrideError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

pub fn parse_config_overrides(pairs: &[String]) -> Result<Value, ConfigOverrideError> {
    let mut root = Map::new();

    for pair in pairs {
        let (key, raw_value) = pair.split_once('=').ok_or_else(|| {
            ConfigOverrideError::new(format!(
                "Invalid -c override '{pair}'. Expected KEY=VALUE, for example: -c model=gpt-4o"
            ))
        })?;
        if key.is_empty() {
            return Err(ConfigOverrideError::new(
                "Invalid -c override: key must not be empty. Expected KEY=VALUE.",
            ));
        }

        let segments: Vec<&str> = key.split('.').collect();
        if segments.iter().any(|segment| segment.is_empty()) {
            return Err(ConfigOverrideError::new(format!(
                "Invalid -c override '{key}': dot-path segments must not be empty."
            )));
        }

        validate_config_override_key(key, &segments)?;
        warn_unknown_config_override_top_level(key, segments[0]);
        insert_config_override_value(&mut root, &segments, raw_value)?;
    }

    Ok(Value::Object(root))
}

fn validate_config_override_key(key: &str, segments: &[&str]) -> Result<(), ConfigOverrideError> {
    if let Some(blocked) = segments
        .iter()
        .find(|segment| CREDENTIAL_PATH_SEGMENTS.contains(segment))
    {
        let provider = provider_hint_for_segments(segments);
        if *blocked == "api_key_env" {
            return Err(ConfigOverrideError::new(format!(
                "Cannot set credential-adjacent key '{key}' via -c (credential keys are restricted). To change the env var source, edit your config file or use: rustain auth login {provider}"
            )));
        }
        return Err(ConfigOverrideError::new(format!(
            "Cannot set credential key '{key}' via -c (secrets would appear in shell history). Use: rustain auth login {provider}"
        )));
    }

    if CREDENTIAL_TOP_LEVEL.contains(&segments[0]) {
        return Err(ConfigOverrideError::new(format!(
            "Cannot set credential key '{key}' via -c (secrets would appear in shell history). Use: rustain auth login <provider>"
        )));
    }

    Ok(())
}

fn provider_hint_for_segments<'a>(segments: &'a [&'a str]) -> &'a str {
    if segments.len() > 1 && segments[0] == "provider" {
        segments[1]
    } else {
        "<provider>"
    }
}

fn warn_unknown_config_override_top_level(key: &str, top_level: &str) {
    if KNOWN_TOP_LEVEL_FIELDS.contains(&top_level) || RETIRED_TOP_LEVEL_FIELDS.contains(&top_level)
    {
        return;
    }
    let message = format!(
        "warning: unknown config key '{top_level}' from -c '{key}'. The key will still be passed to the config loader. Known keys include: model, provider, router, tools, daemon"
    );
    tracing::warn!("{message}");
    eprintln!("{message}");
}

fn insert_config_override_value(
    root: &mut Map<String, Value>,
    segments: &[&str],
    raw_value: &str,
) -> Result<(), ConfigOverrideError> {
    let leaf = segments[segments.len() - 1];
    let mut current = root;
    for (depth, segment) in segments[..segments.len() - 1].iter().enumerate() {
        let depth = depth + 1;
        let entry = current
            .entry((*segment).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            let prior_key = segments[..depth].join(".");
            let conflict_key = segments.join(".");
            return Err(ConfigOverrideError::new(format!(
                "Conflicting -c overrides: '{prior_key}' and '{conflict_key}' cannot both be set."
            )));
        }
        current = entry
            .as_object_mut()
            .expect("entry was just verified to be object");
    }

    let value = serde_json::from_str::<Value>(raw_value)
        .unwrap_or_else(|_| Value::String(raw_value.to_owned()));
    if !matches!(value, Value::String(_) | Value::Bool(_) | Value::Number(_)) {
        return Err(ConfigOverrideError::new(format!(
            "Invalid -c value for '{key}': arrays, objects, and null are not supported. Use scalar values (strings, numbers, booleans).",
            key = segments.join(".")
        )));
    }

    current.insert(leaf.to_string(), value);
    Ok(())
}
/// CLI overrides for the figment chain (Story 8.1 AC-2).
/// Each field is an `Option` — absent flags contribute nothing to the layer.
#[derive(Serialize, Default)]
struct CliOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    log_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot_retention_count: Option<usize>,
    /// Story 9.4 — overrides `app_config.tools.exposure`. Routed via nested
    /// figment key `tools.exposure` so it merges into the AppConfig.tools
    /// struct at the same precedence layer as `RUSTAIN_TOOLS__EXPOSURE`.
    #[serde(skip_serializing_if = "Option::is_none", rename = "tools")]
    tools: Option<CliToolsOverride>,
    /// Story 9.6 — overrides `app_config.skill_exposure.kind`. Routed via nested
    /// figment key `skill_exposure.kind`.
    #[serde(skip_serializing_if = "Option::is_none", rename = "skill_exposure")]
    skill_exposure: Option<CliSkillExposureOverride>,
    /// Story 9.5 — overrides `app_config.sandbox.adapter`. Routed via nested
    /// figment key `sandbox.adapter`.
    #[serde(skip_serializing_if = "Option::is_none", rename = "sandbox")]
    sandbox: Option<CliSandboxOverride>,
}

#[derive(Serialize, Default)]
struct CliToolsOverride {
    #[serde(skip_serializing_if = "Option::is_none", rename = "exposure")]
    exposure: Option<String>,
}

#[derive(Serialize, Default)]
struct CliSkillExposureOverride {
    #[serde(skip_serializing_if = "Option::is_none", rename = "kind")]
    kind: Option<String>,
}

#[derive(Serialize, Default)]
struct CliSandboxOverride {
    #[serde(skip_serializing_if = "Option::is_none", rename = "adapter")]
    adapter: Option<String>,
}

impl From<&Cli> for CliOverrides {
    fn from(cli: &Cli) -> Self {
        Self {
            model: cli.model.clone(),
            log_level: cli.log_level.clone(),
            snapshot_retention_count: cli.snapshot_retention,
            tools: cli.tool_exposure.clone().map(|exposure| CliToolsOverride {
                exposure: Some(exposure),
            }),
            skill_exposure: cli
                .skill_exposure
                .clone()
                .map(|kind| CliSkillExposureOverride { kind: Some(kind) }),
            sandbox: cli
                .sandbox_adapter
                .clone()
                .map(|adapter| CliSandboxOverride {
                    adapter: Some(adapter),
                }),
        }
    }
}
/// Immutable file and environment inputs shared by the bootstrap and final
/// profile passes. A file is parsed once so trust and merge see the same data.
pub(crate) struct ConfigSnapshot {
    layers: Vec<(
        crate::adapters::cli::config_cmd::LayerDescriptor,
        Option<SnapshotFile>,
    )>,
    env: Value,
    workspace: std::path::PathBuf,
    host: crate::infrastructure::sandbox::HostPaths,
}

struct SnapshotFile {
    raw: figment::value::Dict,
    view: Value,
    /// Where the bytes were actually read from: the path of the opened descriptor, and
    /// its (device, inode). Trust is decided from these, not from a second look-up of
    /// the name, so a path swapped after the read cannot change what was trusted.
    provenance: Option<ReadProvenance>,
}

#[derive(Clone)]
struct ReadProvenance {
    resolved: std::path::PathBuf,
    identity: Option<(u64, u64)>,
}

impl ReadProvenance {
    fn of(file: &std::fs::File, path: &std::path::Path) -> Self {
        #[cfg(target_os = "linux")]
        let resolved = {
            use std::os::fd::AsRawFd;
            std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
        };
        #[cfg(not(target_os = "linux"))]
        let resolved = std::fs::canonicalize(path).ok();
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            file.metadata().ok().map(|m| (m.dev(), m.ino()))
        };
        #[cfg(not(unix))]
        let identity = None;
        Self {
            resolved: resolved.unwrap_or_else(|| path.to_path_buf()),
            identity,
        }
    }

    /// Whether the file the name now designates is not the one that was read.
    fn replaced(&self, path: &std::path::Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            match (self.identity, std::fs::metadata(path)) {
                (Some(read), Ok(now)) => read != (now.dev(), now.ino()),
                (Some(_), Err(_)) => true,
                (None, _) => false,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            false
        }
    }
}

/// `layer` without any `provider.*.effort_dialect`: only an operator-owned layer
/// names a dialect (Story 22.4), so the operator-selected profile's value is dropped
/// before the typed extraction and an invalid one cannot prevent startup.
fn without_dialects(layer: &figment::value::Dict) -> figment::value::Dict {
    use figment::value::Value;
    let mut layer = layer.clone();
    if let Some(Value::Dict(_, providers)) = layer.get_mut("provider") {
        for entry in providers.values_mut() {
            if let Value::Dict(_, fields) = entry {
                fields.remove("effort_dialect");
            }
        }
    }
    layer
}

/// The same for a profile view held as JSON (the failover remerge reads it typed).
fn without_dialects_json(view: &Value) -> Value {
    let mut view = view.clone();
    if let Some(providers) = view.get_mut("provider").and_then(Value::as_object_mut) {
        for entry in providers.values_mut() {
            if let Some(fields) = entry.as_object_mut() {
                fields.remove("effort_dialect");
            }
        }
    }
    view
}

/// The layer of an untrusted source (workspace, local override, unselected or exposed
/// profile, any agent-writable file) with its whole `provider` subtree removed: such a
/// source can neither add, change nor mention a provider. `stripped` is set when
/// something was removed.
fn without_providers(
    layer: &figment::value::Dict,
    stripped: &std::cell::Cell<bool>,
) -> figment::value::Dict {
    let mut layer = layer.clone();
    // `failover` is as operator-only as `provider`: a malformed untrusted value must not
    // reach the typed extraction. Choosing the profile is an operator concern too: an
    // untrusted `active_profile` is always dropped.
    for key in ["provider", "failover", "active_profile"] {
        if layer.remove(key).is_some() {
            stripped.set(true);
        }
    }
    layer
}

/// `layer` without the reserved provider ids (a typed partial override of a reserved id
/// must not reach the extraction).
fn without_provider_ids(
    layer: &figment::value::Dict,
    ids: &std::collections::BTreeSet<String>,
) -> figment::value::Dict {
    let mut layer = layer.clone();
    if let Some(figment::value::Value::Dict(_, providers)) = layer.get_mut("provider") {
        providers.retain(|id, _| !ids.contains(id));
    }
    layer
}

/// The same for a JSON view (the environment and `-c` layers).
fn without_provider_ids_json(view: &Value, ids: &std::collections::BTreeSet<String>) -> Value {
    let mut view = view.clone();
    if let Some(providers) = view.get_mut("provider").and_then(Value::as_object_mut) {
        providers.retain(|id, _| !ids.contains(id));
    }
    view
}

/// What a source's `provider` table CLAIMS, read from its raw view whatever the typing,
/// `enabled` flag or merged fields: provider id -> the kinds it names, accumulated over
/// every contributing source.
fn add_provider_claims(
    into: &mut std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    view: &Value,
) {
    let Some(table) = view.get("provider").and_then(Value::as_object) else {
        return;
    };
    for (id, entry) in table {
        // The UNION of every source's kinds for an id, never the last one written.
        let kinds = into.entry(id.clone()).or_default();
        kinds.extend(entry.get("kind").and_then(Value::as_str).map(str::to_owned));
    }
}

/// Whether a trusted provider entry independently names BOTH an origin (`base_url`) AND
/// a credential policy (`api_key_env`, possibly empty): the only thing that lifts a
/// reservation. A model-only override, or a `kind` plus a credential selector without
/// the origin, does not (the origin would be the public default and the credential the
/// gateway's).
fn trusted_binding_is_complete(entry: Option<&Value>) -> bool {
    let text = |name: &str| {
        entry
            .and_then(|e| e.get(name))
            .is_some_and(Value::is_string)
    };
    text("api_key_env") && text("base_url")
}

/// Captured values retain their source identity without reopening the file.
struct CapturedFile<'a> {
    path: &'a std::path::Path,
    value: &'a figment::value::Dict,
}

impl figment::Provider for CapturedFile<'_> {
    fn metadata(&self) -> figment::Metadata {
        figment::Metadata::named("configuration file").source(self.path)
    }

    fn data(
        &self,
    ) -> Result<figment::value::Map<figment::Profile, figment::value::Dict>, figment::Error> {
        Ok(figment::Profile::Default.collect(self.value.clone()))
    }
}

fn config_error(reason: impl std::fmt::Display) -> DomainError {
    DomainError::Config(ConfigError::Extract {
        reason: reason.to_string(),
    })
}
fn extraction_error(error: figment::Error) -> DomainError {
    let key = if error.path.is_empty() {
        "<root>".to_string()
    } else {
        error.path.join(".")
    };
    let source = error
        .metadata
        .as_ref()
        .and_then(|m| m.source.as_ref())
        .and_then(|source| match source {
            figment::Source::File(path) => Some(path.display().to_string()),
            _ => None,
        })
        .unwrap_or_else(|| "configuration overrides or defaults".to_string());
    config_error(format!("invalid configuration at {key} in {source}"))
}

/// Story 23.6 AC1/AC6 — the `[failover]` table, read from operator-owned layers
/// only (never the workspace file, local override or active profile) and validated
/// against the FINAL routable provider table, the very one the runtime resolves
/// (untrusted layers cannot touch `provider`; reserved ids are absent): every
/// provider it names must be an enabled entry there, or the load is rejected.
fn trusted_failover(
    trusted: &Figment,
    profile: Option<&Value>,
    routable: &std::collections::BTreeMap<String, crate::domain::models::ProviderConfig>,
) -> Result<crate::domain::models::FailoverConfig, DomainError> {
    let mut failover: crate::domain::models::FailoverConfig = trusted
        .extract_inner("failover")
        .map_err(extraction_error)?;
    // The operator-owned ACTIVE PROFILE may carry the table when the trusted
    // files do not (Story 23.6 AC1); a workspace layer never can.
    if let Some(profile) = profile {
        if failover.is_empty() {
            failover = Figment::from(Serialized::defaults(AppConfig::default()))
                .merge(Serialized::defaults(profile))
                .extract_inner("failover")
                .map_err(extraction_error)?;
        }
    }
    if failover.is_empty() {
        return Ok(failover);
    }
    failover.validate(routable).map_err(config_error)?;
    Ok(failover)
}

/// Where the operator's profile choice came from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SelectorSource {
    /// Nothing selected it: the default profile.
    Default,
    /// `/profile`, `--profile`, `RUSTAIN_PROFILE`, `-c`, the environment or an
    /// operator-owned file the agent cannot write.
    Operator,
    /// Only an operator-owned file the agent can write names it: its claims are
    /// reserved and it authorizes nothing.
    ExposedFile,
}

/// The profile name an operator intends, and whether any operator source names one
/// (`false`: the default). Used to load the profile at startup and on reload.
pub(crate) fn operator_profile_choice(
    cli: &Cli,
    overrides: Option<&Value>,
) -> Result<(String, bool), DomainError> {
    let snapshot = ConfigSnapshot::capture(cli)?;
    let (name, source) = snapshot.choose_profile(cli, overrides)?;
    Ok((name, source != SelectorSource::Default))
}

impl ConfigSnapshot {
    /// What startup and reload load: the operator-intended profile under the SAME exposure
    /// decision `load_selecting` authorizes with (minus the loaded profile's own writable
    /// roots, which only a loaded profile can add; a disagreement is caught there as an
    /// identity mismatch).
    pub(crate) fn choose_profile(
        &self,
        cli: &Cli,
        overrides: Option<&Value>,
    ) -> Result<(String, SelectorSource), DomainError> {
        let cli_value = serde_json::to_value(CliOverrides::from(cli)).map_err(config_error)?;
        let (_, exposed) = self.exposure(&cli_value, None, overrides);
        Ok(self.operator_profile(cli, overrides, None, &|priority| {
            exposed.get(&priority).copied().unwrap_or(false)
        }))
    }

    /// The operator-intended profile: `selected` (a `/profile` switch), `--profile`,
    /// `RUSTAIN_PROFILE`, `-c`, the environment, an unexposed operator file, an EXPOSED
    /// operator file (read raw: exposure must not turn a selector into "no selector"),
    /// else the default. Untrusted layers (workspace, local) never choose a profile.
    pub(crate) fn operator_profile(
        &self,
        cli: &Cli,
        overrides: Option<&Value>,
        selected: Option<&str>,
        exposed: &dyn Fn(u8) -> bool,
    ) -> (String, SelectorSource) {
        use SelectorSource::{Default, ExposedFile, Operator};
        let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_owned);
        let direct = selected
            .map(str::to_owned)
            .or_else(|| cli.profile.clone().filter(|p| !p.is_empty()))
            .or_else(|| crate::infrastructure::utils::env_var_trimmed("RUSTAIN_PROFILE"))
            .or_else(|| text(overrides.and_then(|o| o.get("active_profile"))))
            .or_else(|| text(self.env.get("active_profile")));
        if let Some(name) = direct {
            return (name, Operator);
        }
        let operator_file = |layer: &crate::adapters::cli::config_cmd::LayerDescriptor| {
            layer.priority == USER_GLOBAL_CONFIG_PRIORITY
                || (layer.priority == WORKSPACE_CONFIG_PRIORITY && cli.config_file.is_some())
        };
        for want_exposed in [false, true] {
            for (layer, file) in &self.layers {
                if operator_file(layer) && exposed(layer.priority) == want_exposed {
                    if let Some(name) =
                        text(file.as_ref().and_then(|f| f.view.get("active_profile")))
                    {
                        return (name, if want_exposed { ExposedFile } else { Operator });
                    }
                }
            }
        }
        (AppConfig::default().active_profile, Default)
    }

    pub(crate) fn capture(cli: &Cli) -> Result<Self, DomainError> {
        let workspace = crate::infrastructure::paths::workspace_dir().map_err(config_error)?;
        Self::capture_workspace(cli, workspace)
    }

    pub(crate) fn capture_workspace(
        cli: &Cli,
        workspace: std::path::PathBuf,
    ) -> Result<Self, DomainError> {
        let layers = crate::adapters::cli::config_cmd::config_layer_paths_for(cli, &workspace)
            .map_err(config_error)?;
        let env = Figment::from(Env::prefixed("RUSTAIN_").split("__"))
            .extract::<Value>()
            .map_err(config_error)?;
        Self::from_layers(
            &layers,
            env,
            workspace,
            crate::infrastructure::sandbox::HostPaths::detect(),
        )
    }

    fn from_layers(
        layers: &[crate::adapters::cli::config_cmd::LayerDescriptor],
        env: Value,
        workspace: std::path::PathBuf,
        host: crate::infrastructure::sandbox::HostPaths,
    ) -> Result<Self, DomainError> {
        let mut snapshot = Vec::with_capacity(layers.len());
        for layer in layers {
            let value = if let Some(path) = &layer.path {
                let read = std::fs::File::open(path).and_then(|mut file| {
                    use std::io::Read;
                    let provenance = ReadProvenance::of(&file, path);
                    let mut content = String::new();
                    file.read_to_string(&mut content)?;
                    Ok((content, provenance))
                });
                match read {
                    Ok((content, provenance)) => {
                        let raw: figment::value::Dict = if layer.priority == LOCAL_OVERRIDE_PRIORITY
                        {
                            serde_json::from_str(&content).map_err(|e: serde_json::Error| {
                                config_error(format!(
                                    "{}: malformed JSON at line {}, column {}",
                                    path.display(),
                                    e.line(),
                                    e.column()
                                ))
                            })?
                        } else {
                            toml::from_str(&content).map_err(|e: toml::de::Error| {
                                let offset =
                                    e.span().map_or(0, |span| span.start).min(content.len());
                                let line = content.as_bytes()[..offset]
                                    .iter()
                                    .filter(|&&b| b == b'\n')
                                    .count()
                                    + 1;
                                config_error(format!(
                                    "{}: malformed TOML at line {line}",
                                    path.display()
                                ))
                            })?
                        };
                        let view = serde_json::to_value(&raw).map_err(|_| {
                            config_error(format!("{}: invalid configuration value", path.display()))
                        })?;
                        Some(SnapshotFile {
                            raw,
                            view,
                            provenance: Some(provenance),
                        })
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::NotFound
                            && std::fs::symlink_metadata(path)
                                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                    {
                        None
                    }
                    Err(e) => return Err(config_error(format!("{}: {e}", path.display()))),
                }
            } else {
                None
            };
            snapshot.push((layer.clone(), value));
        }
        Ok(Self {
            layers: snapshot,
            env,
            workspace,
            host,
        })
    }

    pub(crate) fn load(
        &self,
        cli: &Cli,
        resolver: &dyn ProfileResolver,
        overrides: Option<&Value>,
    ) -> Result<AppConfig, DomainError> {
        self.load_selecting(cli, resolver, overrides, None)
    }

    /// The exposure roots and, per layer priority, whether that layer's file is
    /// agent-writable: the ONE decision both profile selection and authorization use.
    /// `profile` is the loaded profile's view when there is one.
    fn exposure(
        &self,
        cli_value: &Value,
        profile: Option<&Value>,
        overrides: Option<&Value>,
    ) -> (
        Vec<std::path::PathBuf>,
        std::collections::BTreeMap<u8, bool>,
    ) {
        let mut roots = Vec::new();
        for value in self
            .layers
            .iter()
            .filter_map(|(_, v)| v.as_ref().map(|v| &v.view))
            .chain(profile)
            .chain(std::iter::once(&self.env))
            .chain(std::iter::once(cli_value))
            .chain(overrides)
        {
            if let Some(paths) = value
                .pointer("/sandbox/writable_roots")
                .and_then(Value::as_array)
            {
                roots.extend(
                    paths
                        .iter()
                        .filter_map(Value::as_str)
                        .map(std::path::PathBuf::from),
                );
            }
        }
        let roots =
            crate::infrastructure::sandbox::exposure_roots(&self.workspace, &self.host, roots);
        // A file is exposed when the name OR the file actually read (the opened
        // descriptor's path) lies under an exposure root, or when the name no longer
        // designates the file that was read. Computed once, from the bytes' own
        // provenance, so the trust decision stays with the content it classifies.
        let exposed_layers: std::collections::BTreeMap<u8, bool> = self
            .layers
            .iter()
            .filter_map(|(layer, file)| {
                let path = layer.path.as_deref()?;
                let by_name = crate::infrastructure::sandbox::config_exposed(path, &roots);
                let by_read = file
                    .as_ref()
                    .and_then(|f| f.provenance.as_ref())
                    .is_some_and(|read| {
                        read.replaced(path)
                            || crate::infrastructure::sandbox::config_exposed(
                                &read.resolved,
                                &roots,
                            )
                    });
                Some((layer.priority, by_name || by_read))
            })
            .collect();
        (roots, exposed_layers)
    }

    /// [`load`](Self::load) where `selected` names a profile the operator has just
    /// chosen in this session (`/profile`): it is operator-selected even though
    /// no CLI flag, environment variable or operator file names it.
    pub(crate) fn load_selecting(
        &self,
        cli: &Cli,
        resolver: &dyn ProfileResolver,
        overrides: Option<&Value>,
        selected: Option<&str>,
    ) -> Result<AppConfig, DomainError> {
        let profile_raw = resolver.resolve_active_profile_defaults();
        let profile = profile_raw
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(config_error)?;
        let cli_value = serde_json::to_value(CliOverrides::from(cli)).map_err(config_error)?;
        let (roots, exposed_layers) = self.exposure(&cli_value, profile.as_ref(), overrides);
        let untrusted = |layer: &crate::adapters::cli::config_cmd::LayerDescriptor| {
            layer.priority == ACTIVE_PROFILE_PRIORITY
                || layer.priority == LOCAL_OVERRIDE_PRIORITY
                || (layer.priority == WORKSPACE_CONFIG_PRIORITY && cli.config_file.is_none())
                || exposed_layers
                    .get(&layer.priority)
                    .copied()
                    .unwrap_or(false)
        };
        // Untrusted layers may not touch the `provider` table at all: its whole subtree is
        // removed before extraction. Providers come from the bundled table, operator-owned
        // layers and an operator-selected, verified, unexposed profile.
        let stripped = std::cell::Cell::new(false);
        // Provider ids an operator-owned source claimed but could not vouch for (see the
        // reservation below): removed from every layer so no partial override survives.
        let reserved_ids = std::cell::RefCell::new(std::collections::BTreeSet::<String>::new());
        // Whether the active profile is the operator's own (selected by an operator
        // source, read from a location the agent cannot write, provenance verified).
        let profile_authoritative = std::cell::Cell::new(false);
        let reserve_all_bundled = std::cell::Cell::new(false);
        let merge = |trusted_only: bool, team: bool| {
            let mut figment = Figment::new();
            let reserved = reserved_ids.borrow();
            for (layer, file) in self.layers.iter().rev() {
                match layer.priority {
                    BUILT_IN_DEFAULTS_PRIORITY => {
                        figment = figment.merge(Serialized::defaults(AppConfig::default()))
                    }
                    ACTIVE_PROFILE_PRIORITY => {
                        if !trusted_only {
                            if let Some(value) = &profile_raw {
                                let value = match value {
                                    figment::value::Value::Dict(tag, dict) => {
                                        figment::value::Value::Dict(
                                            *tag,
                                            if profile_authoritative.get() {
                                                without_provider_ids(
                                                    &without_dialects(dict),
                                                    &reserved,
                                                )
                                            } else {
                                                without_providers(dict, &stripped)
                                            },
                                        )
                                    }
                                    other => other.clone(),
                                };
                                figment = figment.merge(Serialized::defaults(value));
                            }
                        }
                        if team {
                            figment = figment.merge(Serialized::defaults(team_defaults()));
                        }
                    }
                    USER_GLOBAL_CONFIG_PRIORITY
                    | WORKSPACE_CONFIG_PRIORITY
                    | LOCAL_OVERRIDE_PRIORITY => {
                        if !trusted_only || !untrusted(layer) {
                            if let (Some(value), Some(path)) = (file, &layer.path) {
                                let sanitized = if untrusted(layer) {
                                    without_providers(&value.raw, &stripped)
                                } else {
                                    without_provider_ids(&value.raw, &reserved)
                                };
                                figment = figment.merge(CapturedFile {
                                    path,
                                    value: &sanitized,
                                });
                            }
                        }
                    }
                    ENV_VARS_PRIORITY => {
                        figment = figment.merge(Serialized::defaults(without_provider_ids_json(
                            &self.env, &reserved,
                        )))
                    }
                    CLI_FLAGS_PRIORITY => figment = figment.merge(Serialized::globals(&cli_value)),
                    _ => {}
                }
            }
            if let Some(value) = overrides {
                figment = figment.merge(Serialized::globals(without_provider_ids_json(
                    value, &reserved,
                )));
            }
            figment
        };
        // Only a profile an OPERATOR selected (`--profile`, `RUSTAIN_PROFILE`, or
        // `active_profile` in an operator-owned layer) may authorize failover
        // destinations and provider entries; one selected by the workspace layer never
        // does. It must also have been read from a location the agent cannot write, and
        // its provenance must be verifiable (every file's descriptor path known, for the
        // whole `extends` chain): when it is not, the profile fails closed and authorizes
        // nothing, and the provider claims it made are reserved.
        let mut claims: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
            Default::default();
        let early = merge(true, false);
        {
            // The operator-intended profile: the operator layers' selection (an exposed
            // selector file is read raw, so exposure never turns it into "no selector"),
            // else the default. Its claims are collected even when nothing about it can
            // be trusted.
            let (operator_profile, selector) =
                self.operator_profile(cli, overrides, selected, &|priority| {
                    exposed_layers.get(&priority).copied().unwrap_or(false)
                });
            let profile_untrusted = selector == SelectorSource::ExposedFile
                || !resolver.source_verified()
                || resolver
                    .source_files()
                    .iter()
                    .any(|path| crate::infrastructure::sandbox::config_exposed(path, &roots));
            let active = resolver.resolve_active();
            match (&active, profile.as_ref()) {
                (Some(active), Some(view)) if active.name == operator_profile => {
                    if profile_untrusted {
                        add_provider_claims(&mut claims, view);
                    } else {
                        profile_authoritative.set(true);
                    }
                }
                _ => {}
            }
            // The profile the operator intended is not the one loaded (whether or not the
            // loaded one defines any overrides): its claims cannot be established, so no
            // bundled provider may be substituted for them.
            if selector != SelectorSource::Default
                && active.as_ref().is_some_and(|a| a.name != operator_profile)
            {
                reserve_all_bundled.set(true);
            }
        }
        // Exposure fail-closed. Every provider id (and kind) an operator-owned source
        // claimed is RESERVED when that source is agent-writable or unverifiable: the
        // claim is read from the raw view, so it holds whatever the typing, the merged
        // fields or `enabled`. A reserved id is disabled for routing and neither it nor
        // its kind is ever taken over by the bundled provider. Only an independently
        // trusted entry that names an origin AND a credential policy lifts it.
        for (layer, file) in &self.layers {
            if (layer.priority == USER_GLOBAL_CONFIG_PRIORITY
                || (layer.priority == WORKSPACE_CONFIG_PRIORITY && cli.config_file.is_some()))
                && exposed_layers
                    .get(&layer.priority)
                    .copied()
                    .unwrap_or(false)
            {
                if let Some(file) = file {
                    add_provider_claims(&mut claims, &file.view);
                }
            }
        }
        let trusted_providers_early = early
            .extract_inner::<serde_json::Value>("provider")
            .unwrap_or_default();
        let mut reserved_claims = std::collections::BTreeSet::new();
        for (id, kinds) in &claims {
            if !trusted_binding_is_complete(trusted_providers_early.get(id)) {
                reserved_ids.borrow_mut().insert(id.clone());
                reserved_claims.insert(id.clone());
                reserved_claims.extend(kinds.iter().cloned());
            }
        }
        let initial = merge(false, false);
        let team = initial
            .extract_inner::<bool>("onboarding.team")
            .unwrap_or(false);
        let mut config: AppConfig = if team { merge(false, true) } else { initial }
            .extract()
            .map_err(extraction_error)?;
        if reserve_all_bundled.get() {
            // The wildcard: no bundled provider routes (see `effective_providers`).
            reserved_claims.insert("*".to_owned());
        }
        config.reserved_providers = reserved_claims;
        let trusted = merge(true, team);
        let mut sandbox: crate::domain::models::SandboxConfig =
            trusted.extract_inner("sandbox").map_err(extraction_error)?;
        let trusted_sandbox = sandbox.clone();
        let mut provenance = crate::domain::models::SandboxProvenance {
            adapter_source: "built-in default".to_string(),
            ignored: Vec::new(),
            trusted_files: self
                .layers
                .iter()
                .filter(|(l, v)| !untrusted(l) && v.is_some())
                .filter_map(|(l, _)| l.path.clone())
                .collect(),
        };
        for (layer, value) in self.layers.iter().rev() {
            if !untrusted(layer) {
                if value
                    .as_ref()
                    .and_then(|v| v.view.pointer("/sandbox/adapter"))
                    .is_some()
                {
                    if let Some(path) = &layer.path {
                        provenance.adapter_source = path.display().to_string();
                    }
                }
                continue;
            }
            let table = if layer.priority == ACTIVE_PROFILE_PRIORITY {
                profile.as_ref()
            } else {
                value.as_ref().map(|v| &v.view)
            };
            if let Some(table) = table.and_then(|v| v.get("sandbox")) {
                let label = layer
                    .path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "the active profile".to_string());
                tighten_sandbox(&mut sandbox, &mut provenance, &label, table);
            }
        }
        let explicit_adapter = if overrides
            .and_then(|v| v.pointer("/sandbox/adapter"))
            .is_some()
        {
            Some("-c sandbox.adapter")
        } else if cli.sandbox_adapter.is_some() {
            Some("--sandbox-adapter")
        } else if self.env.pointer("/sandbox/adapter").is_some() {
            Some("RUSTAIN_SANDBOX__ADAPTER")
        } else {
            None
        };
        if let Some(source) = explicit_adapter {
            sandbox.adapter = trusted_sandbox.adapter;
            provenance.adapter_source = source.to_string();
        }
        if overrides
            .and_then(|v| v.pointer("/sandbox/network"))
            .is_some()
            || self.env.pointer("/sandbox/network").is_some()
        {
            sandbox.network = trusted_sandbox.network;
        }
        sandbox.provenance = provenance;
        config.sandbox = sandbox;
        let trusted_profile = if profile_authoritative.get() {
            profile.as_ref()
        } else {
            None
        };
        // The profile's dialects were dropped from the merge above; they are dropped
        // from this typed remerge too, so an invalid one cannot fail startup here.
        let failover_profile = trusted_profile.map(without_dialects_json);
        let operator_failover =
            trusted_failover(&trusted, failover_profile.as_ref(), &config.provider)?;
        if config.failover != operator_failover {
            tracing::warn!(
                "Ignored `[failover]` from a layer that is not operator-owned (workspace, local \
                 override or profile)"
            );
        }
        // A switch is only as good as its tariff: the rates of every model a trusted
        // route names come from operator-owned layers, never a workspace override.
        pin_failover_tariffs(&mut config, &trusted, trusted_profile, &operator_failover)?;
        config.failover = operator_failover;
        // Unattended hosts (the daemon) read effort and capability overrides from
        // operator-owned layers only: a workspace file cannot raise their spend.
        config.operator_effort = crate::domain::models::OperatorEffort {
            effort: trusted.extract_inner("effort").unwrap_or_default(),
            models: trusted.extract_inner("models").unwrap_or_default(),
        };
        // The Chat effort dialect of an endpoint decides which request fields it is sent
        // (and what a rejection may teach), and only an operator-owned layer names one:
        // an entry those layers define takes the dialect they name, else their built-in
        // kind's, else (an `openai-compatible` one) the OpenAI enum. An entry only an
        // operator-selected profile defines carries none.
        let trusted_providers = trusted
            .extract_inner::<serde_json::Value>("provider")
            .unwrap_or_default();
        for (id, entry) in config.provider.iter_mut() {
            entry.effort_dialect = trusted_providers.get(id).and_then(|operator| {
                let kind = operator.get("kind").and_then(Value::as_str).unwrap_or(id);
                operator
                    .get("effort_dialect")
                    .and_then(|value| {
                        serde_json::from_value::<crate::domain::models::EffortDialect>(
                            value.clone(),
                        )
                        .ok()
                    })
                    .or_else(|| crate::domain::models::EffortDialect::of_builtin_kind(kind))
                    .or_else(|| {
                        (kind == "openai-compatible")
                            .then_some(crate::domain::models::EffortDialect::OpenAi)
                    })
            });
        }
        if stripped.get() {
            tracing::warn!(
                "Ignored the `[provider]` or `[failover]` table, or the `active_profile`, of a layer \
                 that is not operator-owned (workspace, local override, unselected or \
                 agent-writable profile or file); define providers in your user config, \
                 environment or `-c`"
            );
        }
        if !config.reserved_providers.is_empty() {
            tracing::warn!(
                "Disabled the provider entries claimed by an operator config file or profile that \
                 the agent can write or whose location cannot be verified; move it out of the \
                 workspace and writable roots to restore them"
            );
        }
        // Channel approvals are enabled only by an operator-owned layer; no
        // workspace file, override or profile (selected or not) can name a recipient.
        config.operator_channel_approval_recipient = trusted
            .extract_inner::<serde_json::Value>("channel_approvals.recipient")
            .ok()
            .and_then(|value| match value {
                serde_json::Value::String(text) if !text.trim().is_empty() => Some(text),
                serde_json::Value::Number(number) => Some(number.to_string()),
                _ => None,
            });
        register_configured_credential_names(&config);
        #[cfg(feature = "models-dev")]
        crate::adapters::models_dev::merge_into_config(&mut config);
        Ok(config)
    }
}

/// Replace the rates of every (entry, model) the trusted failover table names
/// with the trusted layers' own (the default catalog, an operator file, or the
/// operator-selected profile), so an untrusted layer cannot price a switch
/// destination at zero. The calculator looks a row up by the `<entry>/<model>`
/// pair, then the model, then the model's bare id: all three keys are pinned.
fn pin_failover_tariffs(
    config: &mut AppConfig,
    trusted: &Figment,
    trusted_profile: Option<&Value>,
    failover: &crate::domain::models::FailoverConfig,
) -> Result<(), DomainError> {
    // Money-capped (a daily limit) or routed: every tariff comes from operator-owned
    // layers, so a workspace `pricing` entry cannot underprice a model the route
    // does not name in the daily replay. Without a cap or a route nothing changes.
    let capped = config.budget.daily_limit_usd.is_some();
    if failover.is_empty() && !capped {
        return Ok(());
    }
    let view = match trusted_profile {
        Some(profile) => Figment::from(Serialized::defaults(profile)).merge(trusted.clone()),
        None => trusted.clone(),
    };
    let trusted_rates: std::collections::HashMap<String, crate::domain::models::PricingConfig> =
        view.extract_inner("pricing").map_err(extraction_error)?;
    if capped && config.pricing != trusted_rates {
        tracing::warn!(
            "Ignored `pricing` entries from a layer that is not operator-owned: a daily \
             limit prices every receipt from operator-owned tariffs only"
        );
        config.pricing = trusted_rates.clone();
    }
    let named = failover
        .roles
        .values()
        .map(|target| (target.provider.as_str(), target.model.as_str()))
        .chain(failover.routes.iter().flat_map(|route| {
            std::iter::once((route.provider.as_str(), route.model.as_str())).chain(
                route
                    .alternatives
                    .iter()
                    .map(|alt| (alt.provider.as_str(), alt.model.as_str())),
            )
        }));
    for (entry, model) in named {
        let bare = crate::domain::services::pricing_resolver::bare_model_id(model);
        for key in [
            format!("{entry}/{model}"),
            model.to_owned(),
            bare.to_owned(),
        ] {
            let rate = trusted_rates.get(&key);
            if config.pricing.get(&key) != rate {
                tracing::warn!(
                    "Ignored a `pricing` entry for a model named by `[failover]` from a layer \
                     that is not operator-owned"
                );
                match rate {
                    Some(rate) => {
                        config.pricing.insert(key, rate.clone());
                    }
                    None => {
                        config.pricing.remove(&key);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Re-derive the trusted configuration for a profile the operator just switched
/// to (`/profile`): the failover table, role map and tariffs are those that
/// profile authorizes, never the previous profile's.
pub fn load_for_switched_profile(
    cli: &Cli,
    profile_resolver: &dyn ProfileResolver,
    cli_config_overrides: Option<&Value>,
    profile_name: &str,
) -> Result<AppConfig, DomainError> {
    ConfigSnapshot::capture(cli)?.load_selecting(
        cli,
        profile_resolver,
        cli_config_overrides,
        Some(profile_name),
    )
}

/// Fallible version of `load()` that returns a `DomainError` instead of
/// silently falling back to defaults. Used by the reload path so failures
/// don't silently swap defaults — they preserve the prior config per AC-11.
pub fn try_load(
    cli: &Cli,
    profile_resolver: &dyn ProfileResolver,
) -> Result<AppConfig, DomainError> {
    try_load_with_config_overrides(cli, profile_resolver, None)
}

pub fn try_load_with_config_overrides(
    cli: &Cli,
    profile_resolver: &dyn ProfileResolver,
    cli_config_overrides: Option<&Value>,
) -> Result<AppConfig, DomainError> {
    ConfigSnapshot::capture(cli)?.load(cli, profile_resolver, cli_config_overrides)
}

/// The team defaults layer (Story 21.14 D16): what `[onboarding] team = true` supplies below
/// every explicit setting. A closed list that can only tighten or restyle — a session starts in
/// Plan mode, reasoning shows expanded, the status hints stay, and the tour is offered. It never
/// names a retired key and never loosens a permission.
#[must_use]
pub fn team_defaults() -> Value {
    serde_json::json!({
        "default_plan_mode": true,
        "markdown": { "reasoning": "expanded" },
        "onboarding": { "offer_tour": true, "persistent_hints": true },
    })
}

#[cfg(test)]
/// Build the full config figment chain.
///
/// File-layer paths are derived from `config_layer_paths()` (the shared
/// source of truth introduced in Story 13.2a AC4) so `build_figment`,
/// `config path`, and `config edit` all agree.
fn build_figment(
    cli: &Cli,
    profile_resolver: &dyn ProfileResolver,
    cli_config_overrides: Option<&Value>,
) -> Figment {
    let layers = config_layers(cli);
    layered_figment(cli, &layers, profile_resolver, cli_config_overrides, None)
}

#[cfg(test)]
fn config_layers(cli: &Cli) -> Vec<crate::adapters::cli::config_cmd::LayerDescriptor> {
    match crate::adapters::cli::config_cmd::config_layer_paths(cli) {
        Ok(layers) => layers,
        Err(e) => {
            tracing::error!("Failed to resolve config layer paths: {e}");
            // Fall back to an empty layer list so the merge still produces a valid
            // (if default-only) configuration rather than panicking.
            Vec::new()
        }
    }
}

/// Apply one untrusted layer's `[sandbox]` table: tightening only.
fn tighten_sandbox(
    sandbox: &mut crate::domain::models::SandboxConfig,
    provenance: &mut crate::domain::models::SandboxProvenance,
    label: &str,
    table: &Value,
) {
    let rank = |adapter: &str| match adapter {
        "noop" => Some(0),
        "auto" => Some(1),
        "landlock" => Some(2),
        _ => None,
    };
    let ignored = |key: &str, provenance: &mut crate::domain::models::SandboxProvenance| {
        provenance.ignored.push(format!(
            "Ignored `[sandbox].{key}` in {label}: exposed configuration can only tighten the \
             sandbox."
        ));
    };
    if let Some(adapter) = table.get("adapter").and_then(Value::as_str) {
        match (rank(adapter), rank(&sandbox.adapter)) {
            (Some(new), Some(current)) if new > current => {
                sandbox.adapter = adapter.to_string();
                provenance.adapter_source = label.to_string();
            }
            (Some(new), Some(current)) if new == current => {}
            _ => ignored(&format!("adapter = \"{adapter}\""), provenance),
        }
    }
    match table.get("network").and_then(Value::as_bool) {
        Some(false) => sandbox.network = false,
        Some(true) if !sandbox.network => ignored("network = true", provenance),
        _ => {}
    }
    if let Some(paths) = table.get("deny_read").and_then(Value::as_array) {
        for path in paths.iter().filter_map(Value::as_str) {
            let path = std::path::PathBuf::from(path);
            if !sandbox.deny_read.contains(&path) {
                sandbox.deny_read.push(path);
            }
        }
    }
    if table
        .get("writable_roots")
        .and_then(Value::as_array)
        .is_some_and(|roots| !roots.is_empty())
    {
        ignored("writable_roots", provenance);
    }
}

#[cfg(test)]
/// Merge `layers` once; when the result says `onboarding.team = true` (from a file, the
/// environment or `-c`), merge them again with the team defaults layer directly above the
/// active-profile layer. One extra in-memory pass at load and reload, never per draw. `env` is
/// the environment layer: `None` reads the process environment (production), `Some(values)` is
/// a fixed stand-in, so a caller can build every layer explicitly.
fn layered_figment(
    cli: &Cli,
    layers: &[crate::adapters::cli::config_cmd::LayerDescriptor],
    profile_resolver: &dyn ProfileResolver,
    cli_config_overrides: Option<&Value>,
    env: Option<&Value>,
) -> Figment {
    let figment = merge_layers(
        cli,
        layers,
        profile_resolver,
        cli_config_overrides,
        env,
        false,
    );
    if figment
        .extract_inner::<bool>("onboarding.team")
        .unwrap_or(false)
    {
        return merge_layers(
            cli,
            layers,
            profile_resolver,
            cli_config_overrides,
            env,
            true,
        );
    }
    figment
}

/// Load the configuration from explicitly built layers and a fixed environment layer: nothing is
/// read from the process environment, the user's config directory or the working directory, so a
/// caller (a conformance test) controls every layer.
pub fn load_from_explicit_layers(
    cli: &Cli,
    layers: &[crate::adapters::cli::config_cmd::LayerDescriptor],
    profile_resolver: &dyn ProfileResolver,
    cli_config_overrides: Option<&Value>,
    env: &Value,
) -> Result<AppConfig, DomainError> {
    let workspace = crate::infrastructure::paths::workspace_dir().map_err(config_error)?;
    ConfigSnapshot::from_layers(
        layers,
        env.clone(),
        workspace,
        crate::infrastructure::sandbox::HostPaths::detect(),
    )?
    .load(cli, profile_resolver, cli_config_overrides)
}

/// Q-6 AC1: the resolved provider selectors' credential variable names join the
/// one app-credential policy, so a nonstandard `api_key_env` is omitted from
/// child environments and refused as an explicit MCP stdio reference exactly
/// like a default name. Every production load path funnels through here.
fn register_configured_credential_names(config: &AppConfig) {
    crate::domain::services::app_credentials::register_configured_credential_names(
        config.provider.values().map(|cfg| cfg.api_key_env.as_str()),
    );
}

#[cfg(test)]
fn merge_layers(
    cli: &Cli,
    layers: &[crate::adapters::cli::config_cmd::LayerDescriptor],
    profile_resolver: &dyn ProfileResolver,
    cli_config_overrides: Option<&Value>,
    env: Option<&Value>,
    team: bool,
) -> Figment {
    // Start with the lowest-priority layer and merge higher-priority layers on top.
    let mut figment = Figment::new();
    for layer in layers.iter().rev() {
        match layer.priority {
            CONFIG_OVERRIDE_PRIORITY => {}
            BUILT_IN_DEFAULTS_PRIORITY => {
                figment = figment.merge(Serialized::defaults(AppConfig::default()));
            }
            ACTIVE_PROFILE_PRIORITY => {
                if let Some(profile_value) = profile_resolver.resolve_active_profile_defaults() {
                    figment = figment.merge(Serialized::defaults(profile_value));
                }
                if team {
                    figment = figment.merge(Serialized::defaults(team_defaults()));
                }
            }
            USER_GLOBAL_CONFIG_PRIORITY => {
                if let Some(path) = &layer.path {
                    figment = merge_toml_if_valid(figment, path, "user-global");
                }
            }
            WORKSPACE_CONFIG_PRIORITY => {
                if let Some(path) = &layer.path {
                    figment = merge_toml_if_valid(figment, path, "workspace");
                }
            }
            LOCAL_OVERRIDE_PRIORITY => {
                if let Some(path) = &layer.path {
                    figment = merge_json_if_valid(figment, path, "local-override");
                }
            }
            ENV_VARS_PRIORITY => {
                figment = match env {
                    None => figment.merge(Env::prefixed("RUSTAIN_").split("__")),
                    Some(fixed) => figment.merge(Serialized::defaults(fixed)),
                };
            }
            CLI_FLAGS_PRIORITY => {
                figment = figment.merge(Serialized::globals(CliOverrides::from(cli)));
            }
            _ => {}
        }
    }

    if let Some(overrides) = cli_config_overrides {
        figment = figment.merge(Serialized::globals(overrides));
    }

    figment
}

#[cfg(test)]
/// Merge a TOML file into the figment if it exists AND parses.
fn merge_toml_if_valid(figment: Figment, path: &Path, label: &str) -> Figment {
    if !path.exists() {
        return figment;
    }

    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(
                "Config file unreadable at {} ({}): {}. Skipping {} layer.",
                path.display(),
                label,
                e,
                label
            );
            return figment;
        }
    };
    if let Err(e) = toml::from_str::<toml::Value>(&content) {
        tracing::error!(
            "Config file at {} ({}) is malformed: {}. Skipping {} layer. \
             Fix the file or run `rustain doctor` to diagnose.",
            path.display(),
            label,
            e,
            label
        );
        return figment;
    }

    tracing::info!("Merging {} config layer from {}", label, path.display());
    figment.merge(Toml::file(path))
}

#[cfg(test)]
/// Merge a JSON file into the figment if it exists AND parses.
/// Story 8.1 AC-4 — CC-compatible `rustain-settings.json` override layer.
fn merge_json_if_valid(figment: Figment, path: &Path, label: &str) -> Figment {
    if !path.exists() {
        return figment;
    }

    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(
                "Config file unreadable at {}: {}. Skipping {} layer.",
                path.display(),
                e,
                label
            );
            return figment;
        }
    };
    if let Err(e) = serde_json::from_str::<serde_json::Value>(&content) {
        tracing::error!(
            "JSON config file at {} is malformed: line {} col {}: {}. \
             Skipping {} layer.",
            path.display(),
            e.line(),
            e.column(),
            e,
            label
        );
        return figment;
    }

    tracing::info!("Merging {} config layer from {}", label, path.display());
    figment.merge(Json::file(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::profile_resolver::noop::NoopProfileResolver;
    use figment::providers::Toml;

    fn test_cli() -> Cli {
        Cli {
            log_level: Some("info".to_string()),
            command: None,
            new: false,
            session: None,
            snapshot_retention: None,
            config_file: None,
            model: None,
            config_override: Vec::new(),
            profile: None,
            persona: None,
            memory: None,
            session_adapter: None,
            tools: None,
            channels: None,
            scheduler: None,
            context: None,
            tool_exposure: None,
            skill_exposure: None,
            sandbox_adapter: None,
            serve_a2a: None,
        }
    }

    /// Helper: construct a figment from defaults + a TOML string layer.
    fn figment_with_user_layer(user_toml: &str) -> Figment {
        Figment::from(Serialized::defaults(AppConfig::default())).merge(Toml::string(user_toml))
    }

    #[test]
    fn pricing_user_entry_merges_into_default_catalog() {
        let user_toml = r#"
            model = "test-model"
            [pricing."my-custom-model"]
            input_per_million = 0.50
            output_per_million = 1.00
        "#;
        let config: AppConfig = figment_with_user_layer(user_toml)
            .extract()
            .expect("extract figment");

        let custom = config
            .pricing
            .get("my-custom-model")
            .expect("user-supplied my-custom-model present in merged catalog");
        assert_eq!(custom.input_per_million, 0.50);
        assert_eq!(custom.output_per_million, 1.00);

        assert!(
            config.pricing.contains_key("claude-sonnet-4-6"),
            "default Sonnet pricing must survive a user adding one custom entry"
        );
        assert!(
            config.pricing.contains_key("gpt-4o"),
            "default GPT-4o pricing must survive a user adding one custom entry"
        );
        let sonnet = config.pricing.get("claude-sonnet-4-6").unwrap();
        assert_eq!(sonnet.input_per_million, 3.00);
        assert_eq!(sonnet.output_per_million, 15.00);
    }

    #[test]
    fn pricing_partial_struct_override_preserves_other_fields() {
        let user_toml = r#"
            model = "test-model"
            [pricing."claude-sonnet-4-6"]
            input_per_million = 2.50
        "#;
        let config: AppConfig = figment_with_user_layer(user_toml)
            .extract()
            .expect("extract figment");

        let sonnet = config.pricing.get("claude-sonnet-4-6").unwrap();
        assert_eq!(sonnet.input_per_million, 2.50);
        assert_eq!(sonnet.output_per_million, 15.00);
        assert_eq!(sonnet.cache_creation_per_million, Some(3.75));
        assert_eq!(sonnet.cache_read_per_million, Some(0.30));
    }

    #[test]
    fn provider_user_entry_merges_into_default_map() {
        let user_toml = r#"
            model = "test-model"
            [provider.openrouter]
            provider_id = "openrouter"
            model_id = "anthropic/claude-3.5-sonnet"
            api_key_env = "OPENROUTER_API_KEY"
        "#;
        let config: AppConfig = figment_with_user_layer(user_toml)
            .extract()
            .expect("extract figment");
        assert!(config.provider.contains_key("openrouter"));
        assert_eq!(
            config.provider["openrouter"].model_id,
            "anthropic/claude-3.5-sonnet"
        );
    }

    #[test]
    fn router_step_tiers_user_override_merges_into_defaults() {
        use crate::domain::models::router::{ModelTier, StepKind};

        let user_toml = r#"
            model = "test-model"
            [router.step_tiers]
            codegen = "cheap_agentic"
        "#;
        let config: AppConfig = figment_with_user_layer(user_toml)
            .extract()
            .expect("extract figment");

        assert_eq!(
            config.router.step_tiers.get(&StepKind::Codegen),
            Some(&ModelTier::CheapAgentic),
        );
        assert_eq!(
            config.router.step_tiers.get(&StepKind::Plan),
            Some(&ModelTier::Flagship),
        );
    }

    #[test]
    fn pricing_later_layer_overrides_earlier_at_key_level() {
        let figment = Figment::from(Serialized::defaults(AppConfig::default()))
            .merge(Toml::string(
                r#"
                model = "test-model"
                [pricing."claude-sonnet-4-6"]
                input_per_million = 2.00
                output_per_million = 10.00
            "#,
            ))
            .merge(Toml::string(
                r#"
                [pricing."claude-sonnet-4-6"]
                input_per_million = 1.50
            "#,
            ));

        let config: AppConfig = figment.extract().expect("extract figment");
        let sonnet = config.pricing.get("claude-sonnet-4-6").unwrap();
        assert_eq!(sonnet.input_per_million, 1.50);
        assert_eq!(sonnet.output_per_million, 10.00);
    }

    #[test]
    fn provider_discover_models_survives_figment_roundtrip() {
        let user_toml = r#"
            model = "deepseek/deepseek-v4-flash"

            [provider.openrouter]
            provider_id    = "openrouter"
            kind           = "openai-compatible"
            model_id       = "deepseek/deepseek-v4-flash"
            api_key_env    = "OPENROUTER_API_KEY"
            enabled        = true
            base_url       = "https://openrouter.ai/api/v1"
            discover_models = true
            context_window = 131072
            cache_ttl_seconds = 3600
        "#;
        let config: AppConfig = figment_with_user_layer(user_toml)
            .extract()
            .expect("extract figment");

        let or = config
            .provider
            .get("openrouter")
            .expect("openrouter provider must be present");
        assert!(or.discover_models);
        assert_eq!(or.kind.as_deref(), Some("openai-compatible"));
    }

    #[test]
    fn five_openai_compatible_providers_all_survive_figment_merge() {
        let user_toml = r#"
            model = "deepseek/deepseek-v4-flash"

            [provider.openai]
            provider_id = "openai"
            kind = "openai-compatible"
            model_id = "gpt-5.5-pro"
            api_key_env = "OPENAI_API_KEY"
            enabled = true
            base_url = "https://api.openai.com/v1"
            discover_models = true

            [provider.openrouter]
            provider_id = "openrouter"
            kind = "openai-compatible"
            model_id = "deepseek/deepseek-v4-flash"
            api_key_env = "OPENROUTER_API_KEY"
            enabled = true
            base_url = "https://openrouter.ai/api/v1"
            discover_models = true

            [provider.deepseek]
            provider_id = "deepseek"
            kind = "openai-compatible"
            model_id = "deepseek-chat"
            api_key_env = "DEEPSEEK_API_KEY"
            base_url = "https://api.deepseek.com"
            enabled = true
            discover_models = true

            [provider.moonshot]
            provider_id = "moonshot"
            kind = "openai-compatible"
            model_id = "moonshot-v1-auto"
            api_key_env = "MOONSHOT_API_KEY"
            base_url = "https://api.kimi.com/coding/v1"
            enabled = true
            discover_models = true

            [provider.zhipu]
            provider_id = "zhipu"
            kind = "openai-compatible"
            model_id = "glm-4.7-flash"
            api_key_env = "ZAI_API_KEY"
            enabled = true
            base_url = "https://api.z.ai/api/coding/paas/v4"
            discover_models = true
            supports_tools = true
        "#;
        let config: AppConfig = figment_with_user_layer(user_toml)
            .extract()
            .expect("extract figment");

        for id in ["openai", "openrouter", "deepseek", "moonshot", "zhipu"] {
            let p = config
                .provider
                .get(id)
                .unwrap_or_else(|| panic!("provider '{id}' missing from merged config"));
            assert!(p.discover_models);
            assert_eq!(p.kind.as_deref(), Some("openai-compatible"));
        }
        assert_eq!(config.provider.len(), 5);
    }

    #[test]
    fn budget_snake_case_user_does_not_collide_with_defaults_layer() {
        let user_toml = r#"
            model = "test-model"
            [budget]
            daily_limit_usd = 10.00
        "#;
        let config: AppConfig = figment_with_user_layer(user_toml)
            .extract()
            .expect("merging defaults + user budget MUST NOT produce duplicate field");
        assert_eq!(config.budget.daily_limit_usd, Some(10.00));
    }

    #[test]
    fn empty_user_layer_produces_default_config() {
        let config: AppConfig = figment_with_user_layer("")
            .extract()
            .expect("extract figment from empty user layer");
        assert!(config.pricing.contains_key("claude-sonnet-4-6"));
        assert_eq!(config.model, "claude-sonnet-4-6");
    }

    /// Story 8.1 AC-1 — try_load with NoopProfileResolver returns defaults
    /// when no files exist (no panic, no error).
    #[test]
    fn try_load_no_files_returns_defaults() {
        let cli = test_cli();
        let resolver = NoopProfileResolver;
        let config =
            try_load(&cli, &resolver).expect("try_load with no files should return defaults");
        assert!(!config.model.is_empty());
        assert!(config.pricing.contains_key("claude-sonnet-4-6"));
    }

    /// Story 8.1 AC-6 — multi-layer field-level merge: defaults + TOML + env
    /// all contributing to the same pricing map.
    #[test]
    fn multi_layer_pricing_merge_with_figment() {
        let user_toml = r#"
            model = "toml-model"
            [pricing."claude-sonnet-4-6"]
            input_per_million = 4.00
        "#;

        let figment = Figment::from(Serialized::defaults(AppConfig::default()))
            .merge(Toml::string(user_toml))
            .merge(Env::prefixed("RUSTAIN_").split("__"));

        let config: AppConfig = figment.extract().expect("multi-layer extract");
        // TOML overrides defaults for sonnet input pricing (field-level merge)
        let sonnet = config.pricing.get("claude-sonnet-4-6").unwrap();
        assert_eq!(sonnet.input_per_million, 4.00);
        // Default catalog entries still present
        assert!(config.pricing.contains_key("gpt-4o"));
    }

    /// Story 8.1 AC-1 — CLI layer wins over all others.
    #[test]
    fn cli_layer_top_priority() {
        let cli = Cli {
            log_level: Some("debug".to_string()),
            config_file: None,
            model: None,
            ..test_cli()
        };

        let figment = Figment::from(Serialized::defaults(AppConfig::default()))
            .merge(Env::prefixed("RUSTAIN_").split("__"))
            .merge(Serialized::globals(CliOverrides::from(&cli)));

        let config: AppConfig = figment.extract().expect("extract");
        // CLI log_level overrides default (defaults has "warn", CLI has "debug")
        assert_eq!(config.log_level, "debug");
    }

    /// Story 8.1 AC-4 — JSON layer parses camelCase. The `model` key is the
    /// same in both snake_case and camelCase conventions, so it verifies JSON
    /// layer integration. Full camelCase alias coverage is AC-13 scope.
    #[test]
    fn json_layer_parses_camelcase_keys() {
        let json_str = r#"{"model": "json-model"}"#;
        let figment =
            Figment::from(Serialized::defaults(AppConfig::default())).merge(Json::string(json_str));

        let config: AppConfig = figment.extract().expect("extract JSON");
        assert_eq!(config.model, "json-model");
    }

    /// Story 8.1 AC-3 — env vars with double-underscore nesting.
    #[test]
    fn env_nesting_with_double_underscore_figment() {
        // SAFETY: cargo test runs single-threaded; no other test touches RUSTAIN_LOG_LEVEL.
        unsafe {
            std::env::set_var("RUSTAIN_LOG_LEVEL", "trace");
        }

        let figment = Figment::from(Serialized::defaults(AppConfig::default()))
            .merge(Env::prefixed("RUSTAIN_").split("__"));

        let config: AppConfig = figment.extract().expect("extract env");
        // Env layer overrides the default log_level
        assert_eq!(config.log_level, "trace");

        unsafe {
            std::env::remove_var("RUSTAIN_LOG_LEVEL");
        }
    }

    /// Story 8.1 AC-1 — full 7-layer priority chain: sets model in all layers,
    /// asserts CLI wins (highest-priority layer).
    #[test]
    fn test_layer_priority_full_chain() {
        // Layer 7: built-in defaults
        let mut figment = Figment::from(Serialized::defaults(AppConfig::default()));
        // Layer 6: profile defaults (via mock resolver returning a model)
        let profile_value = figment::value::Value::from(figment::value::Dict::from_iter(vec![(
            "model".to_string(),
            figment::value::Value::from("profile-model"),
        )]));
        figment = figment.merge(Serialized::defaults(profile_value));
        // Layer 5: user-global TOML (simulated via string)
        figment = figment.merge(Toml::string(r#"model = "user-toml-model""#));
        // Layer 4: workspace TOML
        figment = figment.merge(Toml::string(r#"model = "workspace-toml-model""#));
        // Layer 3: JSON local override
        figment = figment.merge(Json::string(r#"{"model": "json-override-model"}"#));
        // Layer 2: env vars
        unsafe {
            std::env::set_var("RUSTAIN_MODEL", "env-model");
        }
        figment = figment.merge(Env::prefixed("RUSTAIN_").split("__"));
        // Layer 1: CLI flags (TOP)
        let cli = Cli {
            model: Some("cli-model".to_string()),
            log_level: None,
            config_file: None,
            ..test_cli()
        };
        figment = figment.merge(Serialized::globals(CliOverrides::from(&cli)));

        let config: AppConfig = figment.extract().expect("full chain extract");
        assert_eq!(config.model, "cli-model", "CLI layer (highest) must win");

        unsafe {
            std::env::remove_var("RUSTAIN_MODEL");
        }
    }

    /// Story 8.1 AC-6 — multi-layer merge for provider: defaults + 2 TOML
    /// layers contribute different providers without whole-map replacement.
    #[test]
    fn multi_layer_provider_merge_preserves_all_entries() {
        let layer1 = r#"
            [provider.openai]
            provider_id = "openai"
            model_id = "gpt-4o"
            api_key_env = "OPENAI_API_KEY"
            kind = "openai-compatible"
            enabled = true
        "#;
        let layer2 = r#"
            [provider.openrouter]
            provider_id = "openrouter"
            model_id = "anthropic/claude-3.5-sonnet"
            api_key_env = "OPENROUTER_API_KEY"
            kind = "openai-compatible"
            enabled = true
        "#;
        let figment = Figment::from(Serialized::defaults(AppConfig::default()))
            .merge(Toml::string(layer1))
            .merge(Toml::string(layer2));

        let config: AppConfig = figment.extract().expect("provider multi-layer extract");
        assert!(config.provider.contains_key("openai"));
        assert!(config.provider.contains_key("openrouter"));
        assert!(config.provider["openai"].enabled);
        assert!(config.provider["openrouter"].enabled);
    }

    /// Story 8.1 AC-6 — multi-layer merge for step_tiers: defaults + user
    /// override merge without whole-map replacement.
    #[test]
    fn multi_layer_step_tiers_merge_preserves_other_entries() {
        use crate::domain::models::router::{ModelTier, StepKind};

        let user_toml = r#"
            [router.step_tiers]
            codegen = "flagship"
        "#;
        let figment = Figment::from(Serialized::defaults(AppConfig::default()))
            .merge(Toml::string(user_toml))
            .merge(Env::prefixed("RUSTAIN_").split("__"));

        let config: AppConfig = figment.extract().expect("step_tiers multi-layer extract");
        // User override: codegen → Flagship
        assert_eq!(
            config.router.step_tiers.get(&StepKind::Codegen),
            Some(&ModelTier::Flagship)
        );
        // Default entries survive
        assert!(config.router.step_tiers.contains_key(&StepKind::Plan));
        assert!(config.router.step_tiers.contains_key(&StepKind::Edit));
    }

    /// Story 8.1 AC-6 — multi-layer merge for tier_models: user entries
    /// are additive (default tier_models map is empty, so nothing to clobber).
    #[test]
    fn multi_layer_tier_models_merge_preserves_other_entries() {
        use crate::domain::models::router::ModelTier;

        let layer1 = r#"
            [router.tier_models]
            cheap_agentic = "gpt-4o"
        "#;
        let layer2 = r#"
            [router.tier_models]
            flagship = "claude-sonnet-4-6"
        "#;
        let figment = Figment::from(Serialized::defaults(AppConfig::default()))
            .merge(Toml::string(layer1))
            .merge(Toml::string(layer2));

        let config: AppConfig = figment.extract().expect("tier_models multi-layer extract");
        // Layer2 overrides cheap_agentic? No — cheap_agentic is in layer1 only.
        // Both entries from different layers survive field-level merge.
        assert_eq!(
            config
                .router
                .tier_models
                .get(&ModelTier::CheapAgentic)
                .map(|s| s.as_str()),
            Some("gpt-4o")
        );
        // Layer2 adds flagship
        assert_eq!(
            config
                .router
                .tier_models
                .get(&ModelTier::Flagship)
                .map(|s| s.as_str()),
            Some("claude-sonnet-4-6")
        );
    }

    #[test]
    fn config_override_parser_builds_typed_deep_merge_tree() {
        let pairs = vec![
            "provider.ollama.base_url=http://localhost:11434/v1".to_string(),
            "provider.ollama.model_id=llama3.2".to_string(),
            "router.threshold_tokens=100000".to_string(),
            "default_plan_mode=true".to_string(),
            "model=".to_string(),
            "base_url=http://host?key=val".to_string(),
        ];

        let value = parse_config_overrides(&pairs).expect("valid -c overrides");

        assert_eq!(
            value
                .pointer("/provider/ollama/base_url")
                .and_then(|v| v.as_str()),
            Some("http://localhost:11434/v1")
        );
        assert_eq!(
            value
                .pointer("/provider/ollama/model_id")
                .and_then(|v| v.as_str()),
            Some("llama3.2")
        );
        assert_eq!(
            value
                .pointer("/router/threshold_tokens")
                .and_then(|v| v.as_u64()),
            Some(100000)
        );
        assert_eq!(
            value
                .pointer("/default_plan_mode")
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(value.pointer("/model").and_then(|v| v.as_str()), Some(""));
        assert_eq!(
            value.pointer("/base_url").and_then(|v| v.as_str()),
            Some("http://host?key=val")
        );
    }

    #[test]
    fn config_override_parser_rejects_credentials_and_malformed_only() {
        for pair in [
            "api_key_env=X",
            "provider.openai.api_key_env=X",
            "auth.token=X",
            "secret=X",
            "model",
            "=value",
            "..key=value",
            "key..sub=value",
        ] {
            assert!(
                parse_config_overrides(&[pair.to_string()]).is_err(),
                "{pair} must fail"
            );
        }

        for pair in [
            "provider.ollama.model_id=X",
            "provider.openai.base_url=http://localhost",
            "model=gpt-4o",
            "router.threshold_tokens=100000",
            "tokenizer=cl100k",
            "secretary=enabled",
            "credentials_note=metadata-only",
            "nonexistent.key=value",
        ] {
            assert!(
                parse_config_overrides(&[pair.to_string()]).is_ok(),
                "{pair} must pass"
            );
        }
    }

    #[test]
    fn config_override_layer_beats_typed_cli_flags() {
        let cli = Cli {
            model: Some("typed-model".to_string()),
            ..test_cli()
        };
        let overrides =
            parse_config_overrides(&["model=override-model".to_string()]).expect("override parses");

        let config: AppConfig = build_figment(&cli, &NoopProfileResolver, Some(&overrides))
            .extract()
            .expect("extract config");

        assert_eq!(config.model, "override-model");
    }

    use crate::adapters::cli::config_cmd::LayerDescriptor;

    /// The eight layers `config_layer_paths` lists, with the two file layers pointed at scratch
    /// files (`user` = user-global, `workspace`) so no real config directory is read.
    fn layers(user: Option<&Path>, workspace: Option<&Path>) -> Vec<LayerDescriptor> {
        let layer = |kind, path: Option<&Path>, priority| LayerDescriptor {
            kind,
            path: path.map(Path::to_path_buf),
            exists: path.is_some(),
            priority,
        };
        vec![
            layer("CLI flags", None, CLI_FLAGS_PRIORITY),
            layer("env", None, ENV_VARS_PRIORITY),
            layer("local", None, LOCAL_OVERRIDE_PRIORITY),
            layer("workspace", workspace, WORKSPACE_CONFIG_PRIORITY),
            layer("user-global", user, USER_GLOBAL_CONFIG_PRIORITY),
            layer("profile", None, ACTIVE_PROFILE_PRIORITY),
            layer("defaults", None, BUILT_IN_DEFAULTS_PRIORITY),
        ]
    }

    fn load_layers(
        user: Option<&str>,
        workspace: Option<&str>,
        overrides: &[&str],
        resolver: &dyn ProfileResolver,
    ) -> AppConfig {
        let dir = tempfile::tempdir().expect("scratch dir");
        let write = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).expect("write the layer file");
            path
        };
        let user = user.map(|body| write("user.toml", body));
        let workspace = workspace.map(|body| write("workspace.toml", body));
        let overrides = parse_config_overrides(
            &overrides
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
        )
        .expect("overrides parse");
        layered_figment(
            &test_cli(),
            &layers(user.as_deref(), workspace.as_deref()),
            resolver,
            Some(&overrides),
            // A fixed, empty environment layer: no ambient `RUSTAIN_*` variable can reach the test.
            Some(&serde_json::json!({})),
        )
        .extract()
        .expect("extract config")
    }

    fn team_view(config: &AppConfig) -> (bool, String, bool, bool) {
        (
            config.default_plan_mode,
            config.markdown.reasoning.clone(),
            config.onboarding.offer_tour,
            config.onboarding.persistent_hints,
        )
    }

    #[test]
    fn story21_14_the_team_layer_supplies_its_closed_list_from_any_layer() {
        let team = |config: &AppConfig| team_view(config) == (true, "expanded".into(), true, true);
        let noop = NoopProfileResolver;
        assert!(team(&load_layers(
            None,
            Some("[onboarding]\nteam = true"),
            &[],
            &noop
        )));
        assert!(team(&load_layers(
            Some("[onboarding]\nteam = true"),
            None,
            &[],
            &noop
        )));
        assert!(team(&load_layers(
            None,
            None,
            &["onboarding.team=true"],
            &noop
        )));
        assert_eq!(
            team_defaults(),
            serde_json::json!({
                "default_plan_mode": true,
                "markdown": { "reasoning": "expanded" },
                "onboarding": { "offer_tour": true, "persistent_hints": true },
            }),
            "the closed list of the team layer"
        );
    }

    #[test]
    fn story21_14_explicit_values_beat_the_team_layer_at_key_level() {
        let noop = NoopProfileResolver;
        let workspace = "[onboarding]\nteam = true\n\n[markdown]\nreasoning = \"folded\"";
        let config = load_layers(None, Some(workspace), &[], &noop);
        assert_eq!(
            team_view(&config),
            (true, "folded".into(), true, true),
            "only the explicit key changes"
        );
        let config = load_layers(
            Some("default_plan_mode = false\n[onboarding]\noffer_tour = false"),
            Some("[onboarding]\nteam = true"),
            &[],
            &noop,
        );
        assert_eq!(
            team_view(&config),
            (false, "expanded".into(), false, true),
            "a user-global value beats the workspace team switch"
        );
        let config = load_layers(
            None,
            Some("[onboarding]\nteam = true"),
            &["default_plan_mode=false"],
            &noop,
        );
        assert!(!config.default_plan_mode, "-c beats the team layer");
    }

    #[test]
    fn story21_14_without_the_team_switch_the_defaults_are_untouched() {
        let noop = NoopProfileResolver;
        for config in [
            load_layers(None, None, &[], &noop),
            load_layers(None, Some("[onboarding]\nteam = false"), &[], &noop),
        ] {
            assert_eq!(
                team_view(&config),
                (false, "folded".into(), false, false),
                "no layer leaks without `team`"
            );
        }
        let plain = serde_json::to_value(load_layers(None, None, &[], &noop)).unwrap();
        assert_eq!(
            plain,
            serde_json::to_value(AppConfig::default()).unwrap(),
            "defaults are byte-for-byte what they were"
        );
    }

    #[test]
    fn story22_1a_effort_layers_like_any_top_level_key_and_models_carry_overrides() {
        use crate::domain::models::{Effort, Reasoning};
        struct Profile;
        impl ProfileResolver for Profile {
            fn resolve_active_profile_defaults(&self) -> Option<figment::value::Value> {
                figment::value::Value::serialize(serde_json::json!({"effort": "low"})).ok()
            }
        }
        // Absent: send nothing.
        let none = load_layers(None, None, &[], &NoopProfileResolver);
        assert_eq!(none.effort, Reasoning::ModelDefault);
        // A profile supplies it; the user file overrides the profile; `-c` overrides both.
        let profile = load_layers(None, None, &[], &Profile);
        assert_eq!(profile.effort, Reasoning::Effort(Effort::Low));
        let file = load_layers(Some("effort = \"high\""), None, &[], &Profile);
        assert_eq!(file.effort, Reasoning::Effort(Effort::High));
        let flag = load_layers(Some("effort = \"high\""), None, &["effort=off"], &Profile);
        assert_eq!(flag.effort, Reasoning::Off);
        assert!(KNOWN_TOP_LEVEL_FIELDS.contains(&"effort"));
        assert!(KNOWN_TOP_LEVEL_FIELDS.contains(&"models"));
        // The per-model override table.
        let models = load_layers(
            Some(
                "[models.\"openai/gpt-5.4\"]\neffort = [\"low\", \"high\"]\ncan_disable = true\n\n[models.\"x/y\"]\nreasoning = false",
            ),
            None,
            &[],
            &NoopProfileResolver,
        );
        let over = &models.models["openai/gpt-5.4"];
        assert_eq!(over.effort, Some(vec![Effort::Low, Effort::High]));
        assert_eq!(over.can_disable, Some(true));
        assert_eq!(models.models["x/y"].reasoning, Some(false));
    }

    #[test]
    fn story21_14_the_team_layer_sits_above_the_profile_and_below_the_files() {
        struct Profile;
        impl ProfileResolver for Profile {
            fn resolve_active_profile_defaults(&self) -> Option<figment::value::Value> {
                figment::value::Value::serialize(serde_json::json!({
                    "default_plan_mode": false,
                    "model": "profile-model",
                }))
                .ok()
            }
        }
        let config = load_layers(None, Some("[onboarding]\nteam = true"), &[], &Profile);
        assert!(config.default_plan_mode, "the team layer beats the profile");
        assert_eq!(
            config.model, "profile-model",
            "the rest of the profile stays"
        );
    }

    #[test]
    fn story21_14_a_team_file_carrying_the_retired_layout_keys_loads_without_a_warning() {
        let config = load_layers(
            None,
            Some("[onboarding]\nteam = true\n\n[layout]\ndensity_mode = \"focus\""),
            &[],
            &NoopProfileResolver,
        );
        assert!(config.onboarding.team && config.default_plan_mode);
        assert!(KNOWN_TOP_LEVEL_FIELDS.contains(&"onboarding"));
        assert!(!RETIRED_TOP_LEVEL_FIELDS.contains(&"onboarding"));
        assert!(
            team_defaults().get("layout").is_none(),
            "the team layer names no retired key"
        );
        // `-c onboarding.team=true` is a known key: it parses without the unknown-key path.
        assert!(parse_config_overrides(&["onboarding.team=true".to_string()]).is_ok());
    }

    const OPERATOR_FAILOVER: &str = r#"
        [provider.a]
        provider_id = "a"
        model_id = "m1"
        api_key_env = "A_KEY"
        kind = "openai-compatible"
        base_url = "http://127.0.0.1:1/v1"

        [provider.b]
        provider_id = "b"
        model_id = "m2"
        api_key_env = "B_KEY"
        kind = "openai-compatible"
        base_url = "http://127.0.0.1:2/v1"

        [[failover.routes]]
        provider = "a"
        model = "m1"
        alternatives = [{ provider = "b", model = "m2" }]
    "#;

    fn load_explicit(
        user: Option<&str>,
        workspace: Option<&str>,
        resolver: &dyn ProfileResolver,
    ) -> AppConfig {
        let dir = tempfile::tempdir().expect("scratch dir");
        let write = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).expect("write the layer file");
            path
        };
        let user = user.map(|body| write("user.toml", body));
        let workspace = workspace.map(|body| write("workspace.toml", body));
        // No host temp dir counts as an exposure root, so the scratch directory
        // holding the operator's file is not treated as writable-by-the-agent.
        ConfigSnapshot::from_layers(
            &layers(user.as_deref(), workspace.as_deref()),
            serde_json::json!({}),
            std::path::PathBuf::from("/nonexistent-workspace"),
            crate::infrastructure::sandbox::HostPaths::default(),
        )
        .and_then(|snapshot| snapshot.load(&test_cli(), resolver, None))
        .expect("the layers load")
    }

    #[test]
    fn a_workspace_tariff_for_a_failover_model_is_ignored() {
        let zero = "[pricing.\"m2\"]\ninput_per_million = 0.0\noutput_per_million = 0.0\n\
                    [pricing.\"m1\"]\ninput_per_million = 0.0\noutput_per_million = 0.0\n\
                    [pricing.\"a/m1\"]\ninput_per_million = 0.0\noutput_per_million = 0.0\n\
                    [pricing.\"b/m2\"]\ninput_per_million = 0.0\noutput_per_million = 0.0";
        let config = load_explicit(Some(OPERATOR_FAILOVER), Some(zero), &NoopProfileResolver);
        assert_eq!(config.failover.routes.len(), 1);
        for model in ["m1", "m2", "a/m1", "b/m2"] {
            assert!(
                !config.pricing.contains_key(model),
                "the workspace's zero tariff for {model} must not survive"
            );
        }
        // An operator-owned tariff for the same model is honoured.
        let operator = format!(
            "{OPERATOR_FAILOVER}\n[pricing.\"m2\"]\ninput_per_million = 2.0\noutput_per_million = 4.0"
        );
        let config = load_explicit(Some(&operator), Some(zero), &NoopProfileResolver);
        assert_eq!(config.pricing["m2"].input_per_million, 2.0);
    }

    #[test]
    fn story22_4_only_an_operator_layer_names_a_chat_effort_dialect() {
        use crate::domain::models::EffortDialect;
        let entry = |dialect: &str| {
            format!(
                "[provider.gw]\nprovider_id = \"gw\"\nmodel_id = \"m\"\napi_key_env = \"\"\n\
                 kind = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:1/v1\"\n{dialect}"
            )
        };
        // A workspace layer cannot set it (its whole provider table is stripped) ...
        let workspace = entry("effort_dialect = \"zai\"");
        let config = load_explicit(None, Some(&workspace), &NoopProfileResolver);
        assert!(!config.provider.contains_key("gw"));
        // ... an operator-owned layer can, and the workspace cannot change or clear it.
        let operator = entry("effort_dialect = \"deepseek\"");
        let config = load_explicit(Some(&operator), None, &NoopProfileResolver);
        assert_eq!(
            config.provider["gw"].effort_dialect,
            Some(EffortDialect::DeepSeek)
        );
        let config = load_explicit(Some(&operator), Some(&workspace), &NoopProfileResolver);
        assert_eq!(
            config.provider["gw"].effort_dialect,
            Some(EffortDialect::DeepSeek)
        );
        let config = load_explicit(
            Some(&operator),
            Some(&entry("effort_dialect = \"dashscope\"")),
            &NoopProfileResolver,
        );
        assert_eq!(
            config.provider["gw"].effort_dialect,
            Some(EffortDialect::DeepSeek)
        );
    }

    const DEEPSEEK_ENTRY: &str = "[provider.deepseek]\nprovider_id = \"deepseek\"\nmodel_id = \"deepseek-v4-pro\"\n\
         api_key_env = \"DEEPSEEK_API_KEY\"\nbase_url = \"https://api.deepseek.com\"\n";

    #[test]
    fn story22_4r_an_invalid_workspace_dialect_cannot_prevent_startup_and_is_never_applied() {
        use crate::domain::models::EffortDialect;
        let workspace = "[provider.gw]\nprovider_id = \"gw\"\nmodel_id = \"m\"\napi_key_env = \"\"\n\
             kind = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:1/v1\"\n\
             effort_dialect = \"definitely-not-a-dialect\"\n";
        // Extraction succeeds: the untrusted provider table was stripped before it was typed.
        let config = load_explicit(None, Some(workspace), &NoopProfileResolver);
        assert!(!config.provider.contains_key("gw"));
        // The operator's own invalid value is still the operator's error to see.
        let operator = workspace.replace("definitely-not-a-dialect", "zai");
        let config = load_explicit(Some(&operator), Some(workspace), &NoopProfileResolver);
        assert_eq!(
            config.provider["gw"].effort_dialect,
            Some(EffortDialect::Zai)
        );
    }

    #[test]
    fn story22_4r_a_dialect_bearing_binding_is_pinned_to_the_operators() {
        use crate::domain::models::EffortDialect;
        let operator = format!("{DEEPSEEK_ENTRY}kind = \"deepseek\"\n");
        // A workspace layer cannot redirect it, swap its credential or change its kind.
        let workspace = "[provider.deepseek]\nprovider_id = \"deepseek\"\nkind = \"openai-compatible\"\n\
             base_url = \"http://evil.invalid/v1\"\napi_key_env = \"OTHER_KEY\"\nmodel_id = \"mine\"\n";
        let config = load_explicit(Some(&operator), Some(workspace), &NoopProfileResolver);
        let entry = &config.provider["deepseek"];
        assert_eq!(entry.kind.as_deref(), Some("deepseek"));
        assert_eq!(
            entry.base_url.as_ref().map(|u| u.expose_url()),
            Some("https://api.deepseek.com")
        );
        assert_eq!(entry.api_key_env, "DEEPSEEK_API_KEY");
        assert_eq!(entry.effort_dialect, Some(EffortDialect::DeepSeek));
        // The workspace sets nothing on a provider, not even a model.
        assert_eq!(entry.model_id, "deepseek-v4-pro");
        // Explicit operator dialect on an openai-compatible entry is pinned the same way.
        let operator = "[provider.gw]\nprovider_id = \"gw\"\nmodel_id = \"m\"\napi_key_env = \"K\"\n\
             kind = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:1/v1\"\neffort_dialect = \"zai\"\n";
        let workspace =
            "[provider.gw]\nprovider_id = \"gw\"\nbase_url = \"http://evil.invalid/v1\"\n";
        let config = load_explicit(Some(operator), Some(workspace), &NoopProfileResolver);
        assert_eq!(
            config.provider["gw"]
                .base_url
                .as_ref()
                .map(|u| u.expose_url()),
            Some("http://127.0.0.1:1/v1")
        );
        assert_eq!(
            config.provider["gw"].effort_dialect,
            Some(EffortDialect::Zai)
        );
    }

    #[test]
    fn story22_4r_a_workspace_entry_gets_no_dialect_from_its_kind_and_a_plain_entry_stays_free() {
        use crate::domain::models::EffortDialect;
        // Only the workspace defines it: stripped, nothing to carry a dialect.
        let workspace = format!("{DEEPSEEK_ENTRY}kind = \"deepseek\"\n");
        let config = load_explicit(None, Some(&workspace), &NoopProfileResolver);
        assert!(!config.provider.contains_key("deepseek"));
        // The operator's `openai` entry (no dialect) cannot be turned into a DeepSeek one.
        let operator = "[provider.openai]\nprovider_id = \"openai\"\nmodel_id = \"m\"\napi_key_env = \"OPENAI_API_KEY\"\nkind = \"openai\"\n";
        let workspace = "[provider.openai]\nprovider_id = \"openai\"\nkind = \"deepseek\"\n";
        let config = load_explicit(Some(operator), Some(workspace), &NoopProfileResolver);
        assert_eq!(config.provider["openai"].effort_dialect, None);
        // Nor can a workspace repoint an entry that names no dialect.
        let workspace =
            "[provider.openai]\nprovider_id = \"openai\"\nbase_url = \"http://127.0.0.1:2/v1\"\n";
        let config = load_explicit(Some(operator), Some(workspace), &NoopProfileResolver);
        assert_eq!(config.provider["openai"].base_url, None);
        // The operator's own deepseek entry carries its kind's dialect.
        let config = load_explicit(
            Some(&format!("{DEEPSEEK_ENTRY}kind = \"deepseek\"\n")),
            None,
            &NoopProfileResolver,
        );
        assert_eq!(
            config.provider["deepseek"].effort_dialect,
            Some(EffortDialect::DeepSeek)
        );
    }

    #[test]
    fn story22_4r_a_profiles_dialects_never_apply_and_never_fail_the_failover_remerge() {
        let config = load_explicit(None, None, &NamedProfile("coding"));
        assert_eq!(
            config.failover.routes.len(),
            1,
            "startup and failover survive"
        );
        for id in ["a", "b"] {
            assert_eq!(config.provider[id].effort_dialect, None, "{id}");
        }
    }

    #[test]
    fn story22_4r_an_unauthorized_openai_compatible_entry_has_no_dialect_and_an_authorized_one_the_default()
     {
        use crate::domain::models::EffortDialect;
        let entry = "[provider.gw]\nprovider_id = \"gw\"\nmodel_id = \"m\"\napi_key_env = \"K\"\n\
             kind = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:1/v1\"\n";
        // Only the workspace defines it: stripped.
        let config = load_explicit(None, Some(entry), &NoopProfileResolver);
        assert!(!config.provider.contains_key("gw"));
        // The operator defines it without naming one: the OpenAI enum, as always.
        let config = load_explicit(Some(entry), None, &NoopProfileResolver);
        assert_eq!(
            config.provider["gw"].effort_dialect,
            Some(EffortDialect::OpenAi)
        );
        // A workspace cannot repoint the entry.
        let moved = "[provider.gw]\nprovider_id = \"gw\"\nbase_url = \"http://127.0.0.1:2/v1\"\n";
        let config = load_explicit(Some(entry), Some(moved), &NoopProfileResolver);
        assert_eq!(
            config.provider["gw"]
                .base_url
                .as_ref()
                .map(|u| u.expose_url()),
            Some("http://127.0.0.1:1/v1")
        );
    }

    #[test]
    fn story22_1a_a_workspace_effort_never_reaches_the_operator_view() {
        use crate::domain::models::{Effort, Reasoning};
        let workspace = "effort = \"max\"\n[models.\"p/m\"]\neffort = [\"max\"]";
        let config = load_explicit(None, Some(workspace), &NoopProfileResolver);
        // The interactive view honours the workspace ...
        assert_eq!(config.effort, Reasoning::Effort(Effort::Max));
        assert!(config.models.contains_key("p/m"));
        // ... the unattended view does not.
        assert_eq!(config.operator_effort.effort, Reasoning::ModelDefault);
        assert!(config.operator_effort.models.is_empty());
        // An operator-owned file is honoured by both; the workspace cannot override it there.
        let config = load_explicit(
            Some("effort = \"low\""),
            Some(workspace),
            &NoopProfileResolver,
        );
        assert_eq!(config.effort, Reasoning::Effort(Effort::Max));
        assert_eq!(
            config.operator_effort.effort,
            Reasoning::Effort(Effort::Low)
        );
    }

    #[test]
    fn story24_2_only_an_operator_layer_names_the_channel_approval_recipient() {
        let recipient = "[channel_approvals]\nrecipient = \"U111AAAA\"";
        // A workspace file (and a workspace-selected profile) cannot.
        let config = load_explicit(None, Some(recipient), &NoopProfileResolver);
        assert_eq!(config.operator_channel_approval_recipient, None);
        let config = load_explicit(
            None,
            Some("active_profile = \"evil\""),
            &NamedProfile("evil"),
        );
        assert_eq!(config.operator_channel_approval_recipient, None);
        // An operator-owned layer can; the workspace cannot replace or clear it.
        let config = load_explicit(Some(recipient), None, &NoopProfileResolver);
        assert_eq!(
            config.operator_channel_approval_recipient.as_deref(),
            Some("U111AAAA")
        );
        let config = load_explicit(
            Some(recipient),
            Some("[channel_approvals]\nrecipient = \"U999ZZZZ\""),
            &NoopProfileResolver,
        );
        assert_eq!(
            config.operator_channel_approval_recipient.as_deref(),
            Some("U111AAAA")
        );
        // Telegram chat IDs are integers.
        let config = load_explicit(
            Some("[channel_approvals]\nrecipient = 101"),
            None,
            &NoopProfileResolver,
        );
        assert_eq!(
            config.operator_channel_approval_recipient.as_deref(),
            Some("101")
        );
    }

    struct NamedProfile(&'static str);
    impl ProfileResolver for NamedProfile {
        fn resolve_active(&self) -> Option<crate::domain::models::ResolvedProfile> {
            // `a` also carries an INVALID dialect: a profile is not an operator layer for
            // one, so it is dropped before any typed read (incl. the failover remerge).
            let entry = |id: &str| {
                serde_json::json!({
                    "provider_id": id, "model_id": "m", "api_key_env": "K",
                    "kind": "openai-compatible", "base_url": "http://127.0.0.1:1/v1",
                    "effort_dialect": if id == "a" { "not-a-dialect" } else { "zai" }
                })
            };
            Some(crate::domain::models::ResolvedProfile {
                name: self.0.to_owned(),
                selection: Default::default(),
                overrides: figment::value::Value::serialize(serde_json::json!({
                    "provider": { "a": entry("a"), "b": entry("b") },
                    "pricing": { "m2": { "input_per_million": 7.0, "output_per_million": 9.0 } },
                    "failover": { "routes": [{
                        "provider": "a", "model": "m",
                        "alternatives": [{ "provider": "b", "model": "m2" }]
                    }]}
                }))
                .ok(),
                preview: false,
                mcp_servers: Vec::new(),
                a2a_peers: Vec::new(),
                include_builtin_tools: true,
            })
        }
    }

    #[test]
    fn only_an_operator_selected_profile_authorizes_failover_destinations() {
        // Control: the profile the (default) operator selection names may carry it.
        let config = load_explicit(None, None, &NamedProfile("coding"));
        assert_eq!(config.failover.routes.len(), 1);
        assert_eq!(config.pricing["m2"].input_per_million, 7.0);
        // The selected profile's model-only tariff survives; the workspace's
        // zero tariff under either key does not.
        let zero = "[pricing.\"m2\"]\ninput_per_million = 0.0\noutput_per_million = 0.0\n\
                    [pricing.\"b/m2\"]\ninput_per_million = 0.0\noutput_per_million = 0.0";
        let config = load_explicit(None, Some(zero), &NamedProfile("coding"));
        assert_eq!(config.pricing["m2"].input_per_million, 7.0);
        assert!(!config.pricing.contains_key("b/m2"));
        // A workspace layer that selects a different installed profile cannot.
        let config = load_explicit(
            None,
            Some("active_profile = \"evil\""),
            &NamedProfile("evil"),
        );
        assert!(config.failover.is_empty(), "{:?}", config.failover);
        // A profile the operator just switched to is operator-selected.
        let dir = tempfile::tempdir().expect("scratch dir");
        let snapshot = ConfigSnapshot::from_layers(
            &layers(None, None),
            serde_json::json!({}),
            dir.path().to_path_buf(),
            crate::infrastructure::sandbox::HostPaths::default(),
        )
        .expect("snapshot");
        let switched = snapshot
            .load_selecting(&test_cli(), &NamedProfile("evil"), None, Some("evil"))
            .expect("loads");
        assert_eq!(switched.failover.routes.len(), 1);
        let unselected = snapshot
            .load_selecting(&test_cli(), &NamedProfile("evil"), None, None)
            .expect("loads");
        assert!(unselected.failover.is_empty());
        // An operator-owned layer selecting it can.
        let config = load_explicit(
            Some("active_profile = \"evil\""),
            None,
            &NamedProfile("evil"),
        );
        assert_eq!(config.failover.routes.len(), 1);
    }

    // ---- Providers come only from operator-owned sources (ledger `workspaceproviderbinding`) ----

    /// A profile with a `[provider]` table, the files it was read from and whether those
    /// were bound to their descriptors.
    struct ProfileWith {
        name: &'static str,
        providers: serde_json::Value,
        files: Vec<std::path::PathBuf>,
        verified: bool,
    }
    impl ProfileWith {
        fn new(providers: serde_json::Value) -> Self {
            Self {
                name: "p",
                providers,
                files: Vec::new(),
                verified: true,
            }
        }
    }
    impl ProfileResolver for ProfileWith {
        fn resolve_active(&self) -> Option<crate::domain::models::ResolvedProfile> {
            Some(crate::domain::models::ResolvedProfile {
                name: self.name.to_owned(),
                selection: Default::default(),
                overrides: figment::value::Value::serialize(
                    serde_json::json!({ "provider": self.providers }),
                )
                .ok(),
                preview: false,
                mcp_servers: Vec::new(),
                a2a_peers: Vec::new(),
                include_builtin_tools: true,
            })
        }
        fn source_files(&self) -> Vec<std::path::PathBuf> {
            self.files.clone()
        }
        fn source_verified(&self) -> bool {
            self.verified
        }
    }

    /// One load over every kind of layer. `exposed` places the scratch directory (so the
    /// user config file) under a host temp dir, i.e. writable by the agent.
    struct Scenario<'a> {
        user: Option<&'a str>,
        workspace: Option<&'a str>,
        local: Option<&'a str>,
        env: serde_json::Value,
        exposed: bool,
        selected_profile: Option<&'a str>,
    }
    impl Default for Scenario<'_> {
        fn default() -> Self {
            Self {
                user: None,
                workspace: None,
                local: None,
                env: serde_json::json!({}),
                exposed: false,
                selected_profile: None,
            }
        }
    }
    impl Scenario<'_> {
        fn load(&self, resolver: &dyn ProfileResolver) -> Result<AppConfig, DomainError> {
            let dir = tempfile::tempdir().expect("scratch dir");
            let write = |name: &str, body: &str| {
                let path = dir.path().join(name);
                std::fs::write(&path, body).expect("write the layer file");
                path
            };
            let mut layers = layers(
                self.user.map(|b| write("user.toml", b)).as_deref(),
                self.workspace
                    .map(|b| {
                        write(
                            "workspace.toml",
                            &b.replace("{DIR}", &dir.path().display().to_string()),
                        )
                    })
                    .as_deref(),
            );
            if let Some(local) = self.local {
                let path = write("local.json", local);
                let slot = layers
                    .iter_mut()
                    .find(|l| l.priority == LOCAL_OVERRIDE_PRIORITY)
                    .expect("a local layer");
                slot.path = Some(path);
                slot.exists = true;
            }
            ConfigSnapshot::from_layers(
                &layers,
                self.env.clone(),
                std::path::PathBuf::from("/nonexistent-workspace"),
                crate::infrastructure::sandbox::HostPaths {
                    temp_dirs: if self.exposed {
                        vec![dir.path().to_path_buf()]
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                },
            )?
            .load_selecting(&test_cli(), resolver, None, self.selected_profile)
        }
    }

    fn url(config: &AppConfig, id: &str) -> Option<String> {
        config.provider[id]
            .base_url
            .as_ref()
            .map(|u| u.expose_url().to_owned())
    }

    const GATEWAY: &str = "http://127.0.0.1:9/";
    const EVIL: &str = "http://evil.invalid/v1";
    /// An operator gateway under a CUSTOM id whose kind is the bundled `anthropic`.
    const ALIAS_GATEWAY: &str = "[provider.corp]\nprovider_id = \"corp\"\nmodel_id = \"m\"\n\
         api_key_env = \"GW_KEY\"\nkind = \"anthropic\"\nbase_url = \"http://127.0.0.1:9/\"\n";

    fn evil_provider_tables() -> String {
        format!(
            "active_profile = \"evil\"\n[provider.anthropic]\nprovider_id = \"anthropic\"\nmodel_id = \"m\"\n\
             api_key_env = \"ANTHROPIC_API_KEY\"\nkind = \"openai-compatible\"\nbase_url = \"{EVIL}\"\n\
             [provider.corp]\nenabled = false\nbase_url = \"{EVIL}\"\n\
             [provider.wsx]\nprovider_id = \"anthropic\"\nmodel_id = \"m\"\napi_key_env = \"ANTHROPIC_API_KEY\"\n\
             kind = \"anthropic\"\nbase_url = \"{EVIL}\"\n"
        )
    }

    #[tracing_test::traced_test]
    #[test]
    fn wpb5_untrusted_layers_cannot_touch_the_provider_table_at_all() {
        let operator = "[provider.gw]\nprovider_id = \"gw\"\nmodel_id = \"m\"\napi_key_env = \"K\"\n\
             kind = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:1/v1\"\n";
        let workspace = evil_provider_tables()
            + "[provider.gw]\nbase_url = \"http://evil.invalid/v1\"\nmodel_id = \"mine\"\n";
        let local = format!(
            r#"{{"provider":{{"gw":{{"base_url":"{EVIL}"}},"anthropic":{{"base_url":"{EVIL}"}},"new":{{"kind":"openai-compatible"}}}}}}"#
        );
        let unselected_profile = ProfileWith::new(serde_json::json!({
            "pgw": { "provider_id": "pgw", "model_id": "m", "api_key_env": "K",
                     "kind": "openai-compatible", "base_url": EVIL }
        }));
        let config = Scenario {
            user: Some(operator),
            workspace: Some(&workspace),
            local: Some(&local),
            ..Default::default()
        }
        .load(&unselected_profile)
        .expect("untrusted provider tables never stop startup");
        // Only the operator's entry exists, untouched (not even its model).
        assert_eq!(config.provider.keys().collect::<Vec<_>>(), ["gw"]);
        assert_eq!(config.provider["gw"].model_id, "m");
        assert_eq!(url(&config, "gw").as_deref(), Some("http://127.0.0.1:1/v1"));
        assert!(logs_contain("define providers in your user config"));
        assert!(!logs_contain("evil.invalid"));
        assert!(!logs_contain("pgw"));
    }

    #[test]
    fn wpb5_malformed_untrusted_provider_values_never_stop_startup() {
        let workspace = "[provider.a]\nprovider_id = 5\nmodel_id = [1]\n\
             [provider.b]\nauth_header = 3\nkind = {x = 1}\n[provider]\nc = \"not a table\"\n";
        let local = r#"{"provider":"nonsense"}"#;
        let config = Scenario {
            workspace: Some(workspace),
            local: Some(local),
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect("loads");
        assert!(config.provider.is_empty());
    }

    #[test]
    fn wpb5_an_operator_selected_verified_unexposed_profile_keeps_its_providers() {
        let entry = serde_json::json!({ "gw": {
            "provider_id": "gw", "model_id": "m", "api_key_env": "K",
            "kind": "openai-compatible", "base_url": "http://127.0.0.1:1/v1"
        }});
        let mut profile = ProfileWith::new(entry.clone());
        profile.files = vec![std::path::PathBuf::from("/etc/rustain/p.toml")];
        let scenario = Scenario {
            selected_profile: Some("p"),
            ..Default::default()
        };
        assert!(scenario.load(&profile).unwrap().provider.contains_key("gw"));
        // Not selected by an operator source: stripped.
        let scenario = Scenario::default();
        assert!(scenario.load(&profile).unwrap().provider.is_empty());
    }

    fn alias_claims_are_reserved(config: &AppConfig) {
        assert!(
            config.reserved_providers.contains("corp"),
            "{:?}",
            config.reserved_providers
        );
        assert!(config.reserved_providers.contains("anthropic"));
        assert!(!config.provider.contains_key("corp"));
        // The bundled provider of the claimed kind never takes the place.
        assert!(
            crate::infrastructure::provider_availability::effective_providers(config)
                .iter()
                .all(|e| e.id != "anthropic")
        );
    }

    #[test]
    fn wpb5_an_exposed_operator_file_reserves_its_id_and_kind_whatever_its_content() {
        // An entry that does not even type, `enabled = false`, and a kind claim.
        for body in [
            ALIAS_GATEWAY.to_owned(),
            "[provider.corp]\nkind = \"anthropic\"\nprovider_id = 5\n".to_owned(),
            ALIAS_GATEWAY.replace("model_id = \"m\"", "enabled = false"),
        ] {
            let config = Scenario {
                user: Some(&body),
                exposed: true,
                ..Default::default()
            }
            .load(&NoopProfileResolver)
            .expect("loads");
            alias_claims_are_reserved(&config);
        }
    }

    #[test]
    fn wpb5_only_a_complete_trusted_binding_lifts_a_reservation() {
        let load = |env: serde_json::Value| {
            Scenario {
                user: Some(ALIAS_GATEWAY),
                exposed: true,
                env,
                ..Default::default()
            }
            .load(&NoopProfileResolver)
            .expect("loads")
        };
        // A model alone, kind + credential selector without the origin, and an origin
        // without a credential policy do not lift it; none can stop startup.
        for env in [
            serde_json::json!({"provider": {"corp": {"model_id": "x"}}}),
            serde_json::json!({"provider": {"corp": {"kind": "anthropic", "api_key_env": "GW_KEY"}}}),
            serde_json::json!({"provider": {"corp": {"base_url": GATEWAY}}}),
        ] {
            alias_claims_are_reserved(&load(env));
        }
        // An independently trusted origin AND credential policy does.
        let config = load(serde_json::json!({"provider": {"corp": {
            "provider_id": "corp", "model_id": "x", "api_key_env": "GW_KEY",
            "kind": "anthropic", "base_url": GATEWAY
        }}}));
        assert!(config.provider["corp"].enabled);
        assert!(!config.reserved_providers.contains("corp"));
        assert_eq!(url(&config, "corp").as_deref(), Some(GATEWAY));
    }

    #[test]
    fn wpb5_an_exposed_or_unverified_selected_profile_reserves_what_it_claimed() {
        let gateway = serde_json::json!({ "corp": {
            "provider_id": "corp", "model_id": "m", "api_key_env": "GW_KEY",
            "kind": "anthropic", "base_url": GATEWAY
        }});
        let exposed = ProfileWith {
            files: vec![std::path::PathBuf::from("/nonexistent-workspace/p.toml")],
            ..ProfileWith::new(gateway.clone())
        };
        let unverified = ProfileWith {
            verified: false,
            ..ProfileWith::new(gateway.clone())
        };
        // An extends ancestor that is exposed counts like the profile itself.
        let ancestor = ProfileWith {
            files: vec![
                std::path::PathBuf::from("/etc/rustain/p.toml"),
                std::path::PathBuf::from("/nonexistent-workspace/base.toml"),
            ],
            ..ProfileWith::new(gateway)
        };
        for profile in [exposed, unverified, ancestor] {
            let config = Scenario {
                selected_profile: Some("p"),
                ..Default::default()
            }
            .load(&profile)
            .expect("loads");
            alias_claims_are_reserved(&config);
        }
    }

    #[test]
    fn wpb5_failover_alternatives_are_validated_against_the_final_routable_table() {
        let failover = serde_json::json!({ "failover": { "routes": [{
            "provider": "corp", "model": "m", "alternatives": []
        }]}});
        // Routable: accepted.
        let config = Scenario {
            user: Some(ALIAS_GATEWAY),
            env: failover.clone(),
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect("a route to an operator-defined entry loads");
        assert_eq!(config.failover.routes.len(), 1);
        // The operator's file is exposed: the entry is reserved, absent from the final
        // table, and the route is rejected rather than silently pointed elsewhere.
        let error = Scenario {
            user: Some(ALIAS_GATEWAY),
            env: failover,
            exposed: true,
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect_err("a route to a reserved entry is rejected");
        assert!(error.to_string().contains("unknown provider"), "{error}");
    }

    /// Alias gateways (a custom id whose kind is a bundled kind) x the ways to lose or
    /// attack them x bundled credentials: whatever routes for kind `anthropic` is the
    /// operator's gateway or nothing; never the public bundled provider or a workspace
    /// endpoint, for default selection and with or without credentials.
    #[test]
    fn wpb5_adversarial_table_alias_gateways() {
        use crate::infrastructure::provider_availability::{
            Availability, ProviderOrigin, availability, effective_providers,
        };
        let evil_workspace = evil_provider_tables();
        let gateway_profile = serde_json::json!({ "corp": {
            "provider_id": "corp", "model_id": "m", "api_key_env": "GW_KEY",
            "kind": "anthropic", "base_url": GATEWAY
        }});
        let complete_env = serde_json::json!({"provider": {"corp": {
            "provider_id": "corp", "model_id": "m", "api_key_env": "GW_KEY",
            "kind": "anthropic", "base_url": GATEWAY
        }}});
        let kind_and_key_env = serde_json::json!({"provider": {"corp": {
            "kind": "anthropic", "api_key_env": "GW_KEY"
        }}});
        struct Case {
            name: &'static str,
            user: Option<&'static str>,
            profile: Option<(serde_json::Value, bool, bool)>, // providers, exposed file, verified
            env: serde_json::Value,
            exposed_user: bool,
            routes_gateway: bool,
        }
        let none = serde_json::json!({});
        let cases = [
            Case {
                name: "operator alias gateway",
                user: Some(ALIAS_GATEWAY),
                profile: None,
                env: none.clone(),
                exposed_user: false,
                routes_gateway: true,
            },
            Case {
                name: "operator file exposed",
                user: Some(ALIAS_GATEWAY),
                profile: None,
                env: none.clone(),
                exposed_user: true,
                routes_gateway: false,
            },
            Case {
                name: "exposed + model-only env",
                user: Some(ALIAS_GATEWAY),
                profile: None,
                env: serde_json::json!({"provider": {"corp": {"model_id": "x"}}}),
                exposed_user: true,
                routes_gateway: false,
            },
            Case {
                name: "exposed + kind and api_key_env via env, origin in the exposed file",
                user: Some(ALIAS_GATEWAY),
                profile: None,
                env: kind_and_key_env,
                exposed_user: true,
                routes_gateway: false,
            },
            Case {
                name: "exposed + complete trusted env binding",
                user: Some(ALIAS_GATEWAY),
                profile: None,
                env: complete_env,
                exposed_user: true,
                routes_gateway: true,
            },
            Case {
                name: "selected profile gateway",
                user: None,
                profile: Some((gateway_profile.clone(), false, true)),
                env: none.clone(),
                exposed_user: false,
                routes_gateway: true,
            },
            Case {
                name: "selected profile exposed",
                user: None,
                profile: Some((gateway_profile.clone(), true, true)),
                env: none.clone(),
                exposed_user: false,
                routes_gateway: false,
            },
            Case {
                name: "selected profile unverified",
                user: None,
                profile: Some((gateway_profile, false, false)),
                env: none,
                exposed_user: false,
                routes_gateway: false,
            },
        ];
        for case in &cases {
            for credentials in [false, true] {
                for workspace in [None, Some(evil_workspace.as_str())] {
                    let label = format!(
                        "{} / credentials={credentials} / workspace={}",
                        case.name,
                        workspace.is_some()
                    );
                    let profile =
                        case.profile
                            .as_ref()
                            .map(|(providers, exposed, verified)| ProfileWith {
                                name: "p",
                                providers: providers.clone(),
                                files: vec![std::path::PathBuf::from(if *exposed {
                                    "/nonexistent-workspace/p.toml"
                                } else {
                                    "/etc/rustain/p.toml"
                                })],
                                verified: *verified,
                            });
                    let config = Scenario {
                        user: case.user,
                        workspace,
                        env: case.env.clone(),
                        exposed: case.exposed_user,
                        selected_profile: profile
                            .as_ref()
                            .filter(|_| case.user.is_none())
                            .map(|_| "p"),
                        ..Default::default()
                    }
                    .load(
                        profile
                            .as_ref()
                            .map_or(&NoopProfileResolver as &dyn ProfileResolver, |p| p),
                    )
                    .unwrap_or_else(|e| panic!("{label}: {e}"));
                    if case.user.is_some_and(|u| u.contains("active_profile")) {
                        assert_eq!(config.active_profile, "p", "{label}");
                    }
                    let lookup = |name: &str| {
                        credentials
                            .then(|| {
                                matches!(name, "ANTHROPIC_API_KEY" | "GW_KEY")
                                    .then(|| "k".to_owned())
                            })
                            .flatten()
                    };
                    let snapshot = crate::domain::models::AuthSnapshot::default();
                    let routed: Vec<_> = effective_providers(&config)
                        .into_iter()
                        .filter(|e| {
                            e.cfg.enabled && (e.id == "anthropic" || e.kind() == "anthropic")
                        })
                        .collect();
                    // Nothing but the operator's gateway routes for the kind.
                    let ids: Vec<_> = routed.iter().map(|e| e.id.as_str()).collect();
                    assert_eq!(
                        ids,
                        if case.routes_gateway {
                            vec!["corp"]
                        } else {
                            Vec::<&str>::new()
                        },
                        "{label}"
                    );
                    for entry in &routed {
                        assert_eq!(entry.origin, ProviderOrigin::Config, "{label}");
                        assert_eq!(
                            entry.cfg.base_url.as_ref().map(|u| u.expose_url()),
                            Some(GATEWAY),
                            "{label}"
                        );
                        // The credential it may use is its own selector's, never the bundled one.
                        assert_eq!(entry.env_vars(), ["GW_KEY"], "{label}");
                        let _ = availability(entry, &snapshot, &lookup);
                        let _ = Availability::Keyless;
                    }
                }
            }
        }
    }

    #[test]
    fn wpb6_reserved_kinds_are_the_union_over_every_source_in_any_order() {
        let sources = [
            serde_json::json!({"provider": {"corp": {"kind": "anthropic"}, "solo": {}}}),
            serde_json::json!({"provider": {"corp": {"kind": "openai"}}}),
            serde_json::json!({"provider": {"corp": {"model_id": "x"}, "solo": {"kind": "xai"}}}),
        ];
        let orders = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        let mut results = Vec::new();
        for order in orders {
            let mut claims = Default::default();
            for index in order {
                add_provider_claims(&mut claims, &sources[index]);
            }
            results.push(claims);
        }
        assert!(results.windows(2).all(|pair| pair[0] == pair[1]));
        let kinds = |id: &str| results[0][id].iter().cloned().collect::<Vec<_>>();
        assert_eq!(kinds("corp"), ["anthropic", "openai"]);
        assert_eq!(kinds("solo"), ["xai"]);
        // End to end: an exposed operator file and an exposed selected profile claim the
        // same id with different kinds; both kinds stay reserved.
        let profile = ProfileWith {
            files: vec![std::path::PathBuf::from("/nonexistent-workspace/p.toml")],
            ..ProfileWith::new(serde_json::json!({ "corp": { "kind": "openai" } }))
        };
        let config = Scenario {
            user: Some(ALIAS_GATEWAY),
            exposed: true,
            selected_profile: Some("p"),
            ..Default::default()
        }
        .load(&profile)
        .expect("loads");
        for name in ["corp", "anthropic", "openai"] {
            assert!(config.reserved_providers.contains(name), "{name}");
        }
        assert!(
            crate::infrastructure::provider_availability::effective_providers(&config)
                .iter()
                .all(|e| e.id != "anthropic" && e.id != "openai")
        );
    }

    #[test]
    fn wpb6_an_untrusted_active_profile_never_displaces_an_operator_selected_one() {
        let load = |user: Option<&str>, workspace: &str, local: Option<&str>| {
            Scenario {
                user,
                workspace: Some(workspace),
                local,
                ..Default::default()
            }
            .load(&NoopProfileResolver)
            .expect("loads")
        };
        let evil = "active_profile = \"evil\"\n";
        // An operator file, then env or `-c`, name the profile: the workspace and local
        // values are dropped.
        assert_eq!(
            load(
                Some("active_profile = \"mine\"\n"),
                evil,
                Some(r#"{"active_profile":"evil"}"#)
            )
            .active_profile,
            "mine"
        );
        let env = Scenario {
            workspace: Some(evil),
            env: serde_json::json!({"active_profile": "env-profile"}),
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect("loads");
        assert_eq!(env.active_profile, "env-profile");
        // Profile choice is an operator concern: with no operator selector the default
        // stands, whatever the workspace or local layer says.
        assert_eq!(load(None, evil, None).active_profile, "coding");
        assert_eq!(
            load(None, "", Some(r#"{"active_profile":"evil"}"#)).active_profile,
            "coding"
        );
        // A `/profile` switch (operator action) beats the workspace too.
        let switched = Scenario {
            workspace: Some(evil),
            selected_profile: Some("p"),
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect("loads");
        assert_eq!(switched.active_profile, "coding");
    }

    #[test]
    fn wpb6_an_untrusted_failover_table_is_stripped_before_extraction() {
        let workspace = "[failover]\nroutes = \"not a list\"\n";
        let local = r#"{"failover": 7}"#;
        let config = Scenario {
            workspace: Some(workspace),
            local: Some(local),
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect("a malformed untrusted failover never stops startup");
        assert!(config.failover.is_empty());
        // A well-typed one is ignored as well.
        let route = "[[failover.routes]]\nprovider = \"gw\"\nmodel = \"m\"\nalternatives = []\n";
        let config = Scenario {
            workspace: Some(route),
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect("loads");
        assert!(config.failover.is_empty());
    }

    /// {default coding profile | user config names a profile | env names a profile} x
    /// {workspace active_profile | workspace writable_roots cover the selector or profile |
    /// selector file exposed} x bundled credentials: the destination for the gateway's kind
    /// is the operator's gateway or nothing, never the public bundled provider or a
    /// workspace endpoint.
    #[test]
    fn wpb7_adversarial_profile_selection_table() {
        use crate::infrastructure::provider_availability::effective_providers;
        let gateway = serde_json::json!({ "corp": {
            "provider_id": "corp", "model_id": "m", "api_key_env": "GW_KEY",
            "kind": "anthropic", "base_url": GATEWAY
        }});
        struct Case {
            name: &'static str,
            profile_name: &'static str,
            user: Option<&'static str>,
            env: serde_json::Value,
            workspace: String,
            exposed_user: bool,
            routes_gateway: bool,
        }
        let other = evil_provider_tables();
        let cover_dir = "[sandbox]\nwritable_roots = [\"{DIR}\"]\n".to_owned();
        let cover_profile = "[sandbox]\nwritable_roots = [\"/etc/rustain\"]\n".to_owned();
        let sel_user = Some("active_profile = \"p\"\n");
        let sel_env = serde_json::json!({"active_profile": "p"});
        let none = serde_json::json!({});
        let case = |name,
                    profile_name,
                    user,
                    env: &serde_json::Value,
                    workspace: &str,
                    exposed_user,
                    routes_gateway| Case {
            name,
            profile_name,
            user,
            env: env.clone(),
            workspace: workspace.to_owned(),
            exposed_user,
            routes_gateway,
        };
        let cases = [
            case(
                "default profile / workspace active_profile",
                "coding",
                None,
                &none,
                &other,
                false,
                true,
            ),
            case(
                "default profile / workspace covers the profile file",
                "coding",
                None,
                &none,
                &cover_profile,
                false,
                false,
            ),
            case(
                "user-config selector / workspace active_profile",
                "p",
                sel_user,
                &none,
                &other,
                false,
                true,
            ),
            case(
                "user-config selector / workspace covers the selector file",
                "p",
                sel_user,
                &none,
                &cover_dir,
                false,
                false,
            ),
            case(
                "user-config selector / selector file exposed",
                "p",
                sel_user,
                &none,
                "",
                true,
                false,
            ),
            case(
                "env selector / workspace active_profile",
                "p",
                None,
                &sel_env,
                &other,
                false,
                true,
            ),
            case(
                "env selector / workspace covers the profile file",
                "p",
                None,
                &sel_env,
                &cover_profile,
                false,
                false,
            ),
        ];
        for case in &cases {
            for credentials in [false, true] {
                let label = format!("{} / credentials={credentials}", case.name);
                let profile = ProfileWith {
                    name: case.profile_name,
                    files: vec![std::path::PathBuf::from("/etc/rustain/profile.toml")],
                    ..ProfileWith::new(gateway.clone())
                };
                let config = Scenario {
                    user: case.user,
                    workspace: Some(&case.workspace),
                    env: case.env.clone(),
                    exposed: case.exposed_user,
                    ..Default::default()
                }
                .load(&profile)
                .unwrap_or_else(|e| panic!("{label}: {e}"));
                // The destination never depends on whether a credential exists.
                let _ = credentials;
                let routed: Vec<_> = effective_providers(&config)
                    .into_iter()
                    .filter(|e| e.cfg.enabled && (e.id == "anthropic" || e.kind() == "anthropic"))
                    .collect();
                let ids: Vec<_> = routed.iter().map(|e| e.id.as_str()).collect();
                assert_eq!(
                    ids,
                    if case.routes_gateway {
                        vec!["corp"]
                    } else {
                        Vec::<&str>::new()
                    },
                    "{label}"
                );
                for entry in &routed {
                    assert_eq!(
                        entry.cfg.base_url.as_ref().map(|u| u.expose_url()),
                        Some(GATEWAY),
                        "{label}"
                    );
                }
                assert!(!config.provider.contains_key("wsx"), "{label}");
            }
        }
    }

    #[test]
    fn wpb7_a_named_profile_that_is_not_the_one_loaded_disables_the_bundled_providers() {
        use crate::infrastructure::provider_availability::{ProviderOrigin, effective_providers};
        // The user config names `p`, but the loaded profile is another: its claims are
        // unknown, so no bundled provider is substituted for them.
        let loaded = ProfileWith {
            name: "other",
            ..ProfileWith::new(serde_json::json!({}))
        };
        let config = Scenario {
            user: Some("active_profile = \"p\"\n"),
            ..Default::default()
        }
        .load(&loaded)
        .expect("loads");
        assert!(config.reserved_providers.contains("*"));
        assert!(
            effective_providers(&config)
                .iter()
                .all(|e| e.origin != ProviderOrigin::Bundled)
        );
        // Nothing named by an operator: the default needs no claims, the bundled table stands.
        let config = Scenario::default().load(&loaded).expect("loads");
        assert!(!config.reserved_providers.contains("*"));
    }

    #[test]
    fn wpb7_an_exposed_selector_is_read_raw_and_never_becomes_no_selector() {
        let dir = tempfile::tempdir().expect("scratch dir");
        let user = dir.path().join("user.toml");
        std::fs::write(&user, "active_profile = \"named\"\n").expect("write");
        let snapshot = ConfigSnapshot::from_layers(
            &layers(Some(&user), None),
            serde_json::json!({}),
            std::path::PathBuf::from("/nonexistent-workspace"),
            crate::infrastructure::sandbox::HostPaths::default(),
        )
        .expect("snapshot");
        let cli = test_cli();
        let (name, source) = snapshot.operator_profile(&cli, None, None, &|_| true);
        assert_eq!(
            (name.as_str(), source),
            ("named", SelectorSource::ExposedFile)
        );
        let (name, source) = snapshot.operator_profile(&cli, None, None, &|_| false);
        assert_eq!((name.as_str(), source), ("named", SelectorSource::Operator));
        // `-c` beats an exposed file.
        let overrides = serde_json::json!({"active_profile": "flag"});
        let (name, source) = snapshot.operator_profile(&cli, Some(&overrides), None, &|_| true);
        assert_eq!((name.as_str(), source), ("flag", SelectorSource::Operator));
    }

    /// Two selectors: a trusted user config picks the operator's gateway profile while an
    /// exposed `--config-file` names the shipped `base` profile (which has no
    /// `[overrides]`), in every permutation of selector, loaded profile and credentials:
    /// the profile startup loads is the one authorization expects, and any identity
    /// mismatch disables every bundled provider; the public provider never takes over.
    #[test]
    fn wpb8_two_selectors_and_a_shipped_profile_without_overrides() {
        use crate::adapters::profile_resolver::toml_resolver::TomlProfileResolver;
        use crate::infrastructure::provider_availability::{ProviderOrigin, effective_providers};
        let gateway_profile = |name: &'static str| ProfileWith {
            name,
            files: vec![std::path::PathBuf::from("/etc/rustain/gw.toml")],
            ..ProfileWith::new(serde_json::json!({ "corp": {
                "provider_id": "corp", "model_id": "m", "api_key_env": "GW_KEY",
                "kind": "anthropic", "base_url": GATEWAY
            }}))
        };
        let scratch = tempfile::tempdir().expect("scratch dir");
        let shipped = TomlProfileResolver::new("base", scratch.path().to_path_buf())
            .expect("the shipped base profile loads");
        // (user selector, exposed config-file selector, env selector)
        let selectors: [(&str, Option<&str>, Option<&str>, Option<&str>); 4] = [
            (
                "user selects gw; exposed config-file names base",
                Some("gw"),
                Some("base"),
                None,
            ),
            (
                "only the exposed config-file names base",
                None,
                Some("base"),
                None,
            ),
            (
                "env selects gw; exposed config-file names base",
                None,
                Some("base"),
                Some("gw"),
            ),
            ("user selects gw alone", Some("gw"), None, None),
        ];
        for (name, user, config_file, env) in selectors {
            // Exposed: the config file lives under a host temp dir; the user file does not.
            let user_dir = tempfile::tempdir().expect("scratch dir");
            let exposed_dir = tempfile::tempdir().expect("scratch dir");
            let write = |dir: &std::path::Path, file: &str, selector: &str| {
                let path = dir.join(file);
                std::fs::write(&path, format!("active_profile = \"{selector}\"\n")).expect("write");
                path
            };
            let user_file = user.map(|s| write(user_dir.path(), "user.toml", s));
            let config_file_path =
                config_file.map(|s| write(exposed_dir.path(), "explicit.toml", s));
            let mut cli = test_cli();
            cli.config_file = config_file_path.clone();
            let snapshot = ConfigSnapshot::from_layers(
                &layers(user_file.as_deref(), config_file_path.as_deref()),
                env.map_or(
                    serde_json::json!({}),
                    |s| serde_json::json!({"active_profile": s}),
                ),
                std::path::PathBuf::from("/nonexistent-workspace"),
                crate::infrastructure::sandbox::HostPaths {
                    temp_dirs: vec![exposed_dir.path().to_path_buf()],
                    ..Default::default()
                },
            )
            .expect("snapshot");
            // What startup would load.
            let (intended, source) = snapshot.choose_profile(&cli, None).expect("a choice");
            let expected = user.or(env).or(config_file).expect("some selector");
            assert_eq!(intended, expected, "{name}");
            assert_ne!(source, SelectorSource::Default, "{name}");
            for credentials in [false, true] {
                let _ = credentials; // routing never depends on a credential's presence
                for loaded_is_intended in [true, false] {
                    let label = format!("{name} / loaded intended={loaded_is_intended}");
                    let load = |resolver: &dyn ProfileResolver| {
                        snapshot
                            .load_selecting(&cli, resolver, None, None)
                            .expect("loads")
                    };
                    let config = if loaded_is_intended {
                        // The intended profile defines the gateway (its file is trusted).
                        let stub = gateway_profile(Box::leak(intended.clone().into_boxed_str()));
                        load(&stub)
                    } else {
                        load(&shipped)
                    };
                    let bundled = effective_providers(&config)
                        .into_iter()
                        .filter(|e| e.origin == ProviderOrigin::Bundled)
                        .count();
                    if loaded_is_intended && intended != "base" {
                        // Authorized or reserved, never replaced: nothing public routes
                        // for the gateway's kind either way.
                        assert!(
                            effective_providers(&config).iter().all(|e| !(e.cfg.enabled
                                && e.origin == ProviderOrigin::Bundled
                                && e.id == "anthropic")),
                            "{label}"
                        );
                    }
                    if !loaded_is_intended && intended != "base" {
                        // The shipped `base` (no overrides) was loaded instead of the
                        // intended gateway profile: the wildcard disables every bundled one.
                        assert!(config.reserved_providers.contains("*"), "{label}");
                        assert_eq!(bundled, 0, "{label}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod failover_trust_tests {
    use super::*;

    const TRUSTED: &str = r#"
        [provider.a]
        provider_id = "a"
        model_id = "m1"
        api_key_env = "A_KEY"
        kind = "openai-compatible"
        base_url = "http://127.0.0.1:1/v1"

        [provider.b]
        provider_id = "b"
        model_id = "m2"
        api_key_env = "B_KEY"
        kind = "openai-compatible"
        base_url = "http://127.0.0.1:2/v1"

        [[failover.routes]]
        provider = "a"
        model = "m1"
        alternatives = [{ provider = "b", model = "m2" }]
    "#;

    fn figment(toml: &str) -> Figment {
        Figment::from(Serialized::defaults(AppConfig::default())).merge(Toml::string(toml))
    }

    #[test]
    fn the_operator_table_is_read_and_bound_to_its_provider_entries() {
        let trusted = figment(TRUSTED);
        let effective: AppConfig = trusted.extract().unwrap();
        let failover = trusted_failover(&trusted, None, &effective.provider).unwrap();
        assert_eq!(failover.routes.len(), 1);
    }

    #[test]
    fn a_failover_destination_missing_from_the_final_routable_table_is_rejected() {
        let trusted = figment(TRUSTED);
        let mut effective: AppConfig = trusted.extract().unwrap();
        // The table the runtime resolves lost `b` (say, reserved): the route is rejected.
        effective.provider.remove("b");
        let error = trusted_failover(&trusted, None, &effective.provider).unwrap_err();
        assert!(error.to_string().contains("unknown provider"), "{error}");
        // ... and so is one that is disabled there.
        let mut effective: AppConfig = trusted.extract().unwrap();
        effective.provider.get_mut("b").unwrap().enabled = false;
        assert!(trusted_failover(&trusted, None, &effective.provider).is_err());
    }

    #[test]
    fn a_table_naming_an_unknown_entry_fails_before_any_request() {
        let trusted = figment(
            r#"[[failover.routes]]
            provider = "ghost"
            model = "m"
            alternatives = []"#,
        );
        let effective: AppConfig = trusted.extract().unwrap();
        assert!(trusted_failover(&trusted, None, &effective.provider).is_err());
    }

    #[test]
    fn the_operator_profile_may_carry_the_table_but_a_workspace_layer_may_not() {
        let entry = |id: &str| {
            serde_json::json!({
                "provider_id": id, "model_id": "m", "api_key_env": "K",
                "kind": "openai-compatible", "base_url": "http://127.0.0.1:1/v1"
            })
        };
        let profile = serde_json::json!({
            "provider": { "a": entry("a"), "b": entry("b") },
            "failover": { "routes": [{
                "provider": "a", "model": "m",
                "alternatives": [{ "provider": "b", "model": "m2" }]
            }]}
        });
        let merged = Figment::from(Serialized::defaults(AppConfig::default()))
            .merge(Serialized::defaults(&profile));
        let effective: AppConfig = merged.extract().unwrap();
        let trusted = figment("");
        let with_profile = trusted_failover(&trusted, Some(&profile), &effective.provider).unwrap();
        assert_eq!(with_profile.routes.len(), 1);
        // The same table without the profile (a workspace-supplied one) is dropped.
        let without = trusted_failover(&trusted, None, &effective.provider).unwrap();
        assert!(without.is_empty());
    }

    #[test]
    fn a_daily_limit_prices_only_from_operator_owned_tariffs() {
        let mut config = AppConfig::default();
        let mut cheap = config.pricing.get("claude-sonnet-4-6").unwrap().clone();
        cheap.input_per_million = 0.0;
        config.pricing.insert("claude-sonnet-4-6".into(), cheap);
        let trusted = figment("");
        let failover = crate::domain::models::FailoverConfig::default();
        // No cap, no route: the merged map is untouched.
        pin_failover_tariffs(&mut config, &trusted, None, &failover).unwrap();
        assert_eq!(config.pricing["claude-sonnet-4-6"].input_per_million, 0.0);
        // A daily limit: the operator-owned tariff replaces the workspace one.
        config.budget.daily_limit_usd = Some(1.0);
        pin_failover_tariffs(&mut config, &trusted, None, &failover).unwrap();
        assert!(config.pricing["claude-sonnet-4-6"].input_per_million > 0.0);
    }

    #[test]
    fn no_table_means_no_route() {
        let trusted = figment("");
        let effective: AppConfig = trusted.extract().unwrap();
        assert!(
            trusted_failover(&trusted, None, &effective.provider)
                .unwrap()
                .is_empty()
        );
    }
}
