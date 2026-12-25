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
use crate::adapters::shared_room::{MAX_LABEL_BYTES, check_label};
use crate::domain::errors::{ConfigError, DomainError};
use crate::domain::models::{AppConfig, RoomsConfig, RoomsSettingSource};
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
    "work_record",
    "rooms",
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
/// source can neither add, change nor mention a provider, and cannot touch `rooms`.
/// `stripped` is set when something was removed.
fn without_operator_tables(
    layer: &figment::value::Dict,
    stripped: &std::cell::Cell<bool>,
) -> figment::value::Dict {
    let mut layer = layer.clone();
    // `failover` is as operator-only as `provider`: a malformed untrusted value must not
    // reach the typed extraction. Choosing the profile is an operator concern too: an
    // untrusted `active_profile` is always dropped.
    for key in ["provider", "failover", "active_profile", "rooms"] {
        if layer.remove(key).is_some() {
            stripped.set(true);
        }
    }
    layer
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

/// The highest layer that sets `rooms.<key>`.
fn winning<'a>(
    layers: &'a [(&Value, RoomsSettingSource, String)],
    key: &str,
) -> Option<(&'a Value, &'a RoomsSettingSource, &'a str)> {
    let pointer = format!("/rooms/{key}");
    layers.iter().find_map(|(view, source, label)| {
        view.pointer(&pointer)
            .map(|value| (value, source, label.as_str()))
    })
}

fn rooms_key_error(key: &str, layer: &str) -> DomainError {
    config_error(format!("invalid configuration at rooms.{key} in {layer}"))
}

/// A configured room label: one valid line of declared text. The environment and `-c` type
/// their values (`1234` arrives as a number), so a number is read as the digits typed.
fn room_label(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => return None,
    };
    check_label(&text, MAX_LABEL_BYTES).ok()?;
    Some(text)
}

/// The account name the system reports for the effective user of this process, never the
/// environment. `None` when there is none or it is not a valid label.
fn account_name() -> Option<String> {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let mut buffer = vec![0u8; 1024];
    loop {
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: every pointer is valid for the call and `buffer` outlives the use of `entry`.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                entry.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut found,
            )
        };
        if status == libc::ERANGE && buffer.len() < 64 * 1024 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if status != 0 || found.is_null() {
            return None;
        }
        // SAFETY: `getpwuid_r` filled `entry`, and `pw_name` points into `buffer`.
        let name = unsafe { std::ffi::CStr::from_ptr((*entry.as_ptr()).pw_name) };
        let name = name.to_str().ok()?;
        return check_label(name, MAX_LABEL_BYTES)
            .is_ok()
            .then(|| name.to_owned());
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

/// The one fixed refusal for an operator-owned config source the agent can write.
/// The most a config or profile file may hold; a larger one is refused, never read whole.
pub(crate) const MAX_CONFIG_FILE_BYTES: u64 = 1 << 20;

/// Open `path` for DATA without ever blocking: `O_NONBLOCK` lets a FIFO open with no
/// writer, and the opened descriptor must be a regular file (a device such as
/// `/dev/zero`, a FIFO, a socket or a directory is `InvalidInput`). Symlinks are followed:
/// operators stow their files; what they point at is judged by the descriptor.
pub(crate) fn open_regular(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// Read at most [`MAX_CONFIG_FILE_BYTES`] of an opened file; more is `InvalidInput`.
pub(crate) fn read_capped(file: &mut std::fs::File) -> std::io::Result<String> {
    use std::io::Read;
    let mut content = String::new();
    file.take(MAX_CONFIG_FILE_BYTES + 1)
        .read_to_string(&mut content)?;
    if content.len() as u64 > MAX_CONFIG_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "larger than the 1 MiB limit",
        ));
    }
    Ok(content)
}

pub(crate) const MISSING_SOURCE_MESSAGE: &str = "The config file named with --config-file could \
     not be opened; refusing to continue without it";

/// The messages that end startup with exit status 2.
pub(crate) const FATAL_SOURCE_MESSAGES: [&str; 3] = [
    EXPOSED_SOURCE_MESSAGE,
    MISSING_SOURCE_MESSAGE,
    crate::infrastructure::paths::EXPLICIT_CONFIG_DIR_MISSING,
];

pub(crate) const EXPOSED_SOURCE_MESSAGE: &str = "A config file or profile is inside the workspace or a \
     temp directory, where the agent can write it; use a path outside it";

impl ConfigSnapshot {
    pub(crate) fn capture(cli: &Cli) -> Result<Self, DomainError> {
        let workspace = crate::infrastructure::paths::workspace_dir().map_err(config_error)?;
        Self::capture_workspace(cli, workspace)
    }

    pub(crate) fn capture_workspace(
        cli: &Cli,
        workspace: std::path::PathBuf,
    ) -> Result<Self, DomainError> {
        // A file the operator NAMED must open: any failure (missing, permission denied)
        // is the one fixed error, classified here before it can look like an absent layer.
        if let Some(path) = &cli.config_file {
            if open_regular(path).is_err() {
                return Err(config_error(MISSING_SOURCE_MESSAGE));
            }
        }
        let layers = crate::adapters::cli::config_cmd::config_layer_paths_for(cli, &workspace)
            .map_err(config_error)?;
        let env = Figment::from(Env::prefixed("RUSTAIN_").split("__"))
            .extract::<Value>()
            .map_err(config_error)?;
        Self::from_layers_with(
            &layers,
            env,
            workspace,
            crate::infrastructure::sandbox::HostPaths::detect(),
            cli.config_file.as_deref(),
        )
    }

    fn from_layers(
        layers: &[crate::adapters::cli::config_cmd::LayerDescriptor],
        env: Value,
        workspace: std::path::PathBuf,
        host: crate::infrastructure::sandbox::HostPaths,
    ) -> Result<Self, DomainError> {
        Self::from_layers_with(layers, env, workspace, host, None)
    }

    /// `explicit` is the operator's `--config-file`: the one workspace-priority path that
    /// is not agent-controlled, so a non-regular or oversized file there is an error
    /// where the workspace's own files are skipped.
    fn from_layers_with(
        layers: &[crate::adapters::cli::config_cmd::LayerDescriptor],
        env: Value,
        workspace: std::path::PathBuf,
        host: crate::infrastructure::sandbox::HostPaths,
        explicit: Option<&std::path::Path>,
    ) -> Result<Self, DomainError> {
        let mut snapshot = Vec::with_capacity(layers.len());
        for layer in layers {
            let value = if let Some(path) = &layer.path {
                let read = open_regular(path).and_then(|mut file| {
                    let provenance = ReadProvenance::of(&file, path);
                    let content = read_capped(&mut file)?;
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
                    // A file the agent controls (local override, the workspace's own config)
                    // that is not a regular file, or is oversized, is skipped: it must
                    // neither hang nor exhaust startup. An operator-named source is an error.
                    Err(e)
                        if e.kind() == std::io::ErrorKind::InvalidInput
                            && (layer.priority == LOCAL_OVERRIDE_PRIORITY
                                || layer.priority == WORKSPACE_CONFIG_PRIORITY
                                    && explicit != Some(path.as_path())) =>
                    {
                        tracing::warn!(
                            "Ignoring the workspace config file at {}: it is not a regular \
                             file or exceeds the size limit",
                            path.display()
                        );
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

    /// The roots the agent can write: the workspace, host temp/device/cache directories
    /// and the roots OPERATOR sources propose (an operator file, the environment, flags,
    /// `-c`). What the workspace, a local override or a profile proposes never counts:
    /// the sandbox does not honour it.
    fn exposure_roots(
        &self,
        cli: &Cli,
        cli_value: &Value,
        overrides: Option<&Value>,
    ) -> Vec<std::path::PathBuf> {
        let mut roots = Vec::new();
        let operator_views = self
            .layers
            .iter()
            .filter(|(layer, _)| Self::is_operator_file(layer, cli))
            .filter_map(|(_, file)| file.as_ref().map(|file| &file.view));
        for value in operator_views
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
        crate::infrastructure::sandbox::exposure_roots(&self.workspace, &self.host, roots)
    }

    /// The user config and an explicit `--config-file` are operator-owned; the workspace
    /// and local layers are not.
    fn is_operator_file(
        layer: &crate::adapters::cli::config_cmd::LayerDescriptor,
        cli: &Cli,
    ) -> bool {
        layer.priority == USER_GLOBAL_CONFIG_PRIORITY
            || (layer.priority == WORKSPACE_CONFIG_PRIORITY && cli.config_file.is_some())
    }

    /// Whether an operator-owned file that exists is agent-writable: by its name, by the
    /// file the opened descriptor really was, or because the name no longer designates
    /// the file that was read.
    fn operator_file_exposed(&self, cli: &Cli, roots: &[std::path::PathBuf]) -> bool {
        self.layers.iter().any(|(layer, file)| {
            let operator = Self::is_operator_file(layer, cli);
            let (true, Some(path), Some(file)) = (operator, layer.path.as_deref(), file) else {
                return false;
            };
            crate::infrastructure::sandbox::config_exposed(path, roots)
                || file.provenance.as_ref().is_some_and(|read| {
                    read.replaced(path)
                        || crate::infrastructure::sandbox::config_exposed(&read.resolved, roots)
                })
        })
    }

    /// Roots an untrusted layer proposes that would cover an operator-owned file or
    /// profile are ignored (one fixed warning): operator-owned locations are never
    /// agent-writable by workspace request.
    fn warn_on_proposals_over_operator_sources(
        &self,
        cli: &Cli,
        resolver: &dyn ProfileResolver,
        profile: Option<&Value>,
    ) {
        let proposals: Vec<std::path::PathBuf> = self
            .layers
            .iter()
            .filter(|(layer, _)| {
                layer.priority == LOCAL_OVERRIDE_PRIORITY
                    || (layer.priority == WORKSPACE_CONFIG_PRIORITY && cli.config_file.is_none())
            })
            .filter_map(|(_, file)| file.as_ref().map(|file| &file.view))
            .chain(profile)
            .filter_map(|view| view.pointer("/sandbox/writable_roots")?.as_array())
            .flatten()
            .filter_map(Value::as_str)
            .map(std::path::PathBuf::from)
            .collect();
        if proposals.is_empty() {
            return;
        }
        let proposed = crate::infrastructure::sandbox::exposure_roots(
            &self.workspace,
            &crate::infrastructure::sandbox::HostPaths::default(),
            proposals,
        );
        // The workspace itself is always in that list; only the proposals matter.
        let proposed = &proposed[1..];
        let covers = self
            .layers
            .iter()
            .filter_map(|(layer, file)| {
                let operator = layer.priority == USER_GLOBAL_CONFIG_PRIORITY
                    || (layer.priority == WORKSPACE_CONFIG_PRIORITY && cli.config_file.is_some());
                (operator && file.is_some())
                    .then(|| layer.path.clone())
                    .flatten()
            })
            .chain(resolver.source_files())
            .any(|path| crate::infrastructure::sandbox::config_exposed(&path, proposed));
        if covers {
            tracing::warn!(
                "Ignored a request from a layer that is not operator-owned to make a directory \
                 writable that holds your config or profile files"
            );
        }
    }

    /// `[rooms]` from operator-owned layers only, highest first: `-c`, the environment, the
    /// file named with `--config-file`, the user config, the default. Each key is resolved on
    /// its own: the first layer that sets it wins, `false` included. A malformed winning value
    /// (a switch that is not a boolean, a label that is not one valid line of text) is an error
    /// that names the key and the layer, never the value. `operator` defaults to the account
    /// name of the process's effective user.
    fn resolve_rooms(
        &self,
        cli: &Cli,
        overrides: Option<&Value>,
    ) -> Result<(RoomsConfig, RoomsSettingSource), DomainError> {
        let file = |priority: u8| {
            self.layers
                .iter()
                .find(|(layer, _)| layer.priority == priority)
                .and_then(|(layer, file)| Some((layer.path.as_ref()?, &file.as_ref()?.view)))
        };
        let explicit = cli
            .config_file
            .is_some()
            .then(|| file(WORKSPACE_CONFIG_PRIORITY))
            .flatten();
        let layers: Vec<(&Value, RoomsSettingSource, String)> = [
            overrides.map(|view| {
                (
                    view,
                    RoomsSettingSource::Override,
                    "configuration overrides".to_string(),
                )
            }),
            Some((
                &self.env,
                RoomsSettingSource::Environment,
                "the environment".to_string(),
            )),
            explicit.map(|(path, view)| {
                (
                    view,
                    RoomsSettingSource::ExplicitFile(path.clone()),
                    path.display().to_string(),
                )
            }),
            file(USER_GLOBAL_CONFIG_PRIORITY)
                .map(|(path, view)| (view, RoomsSettingSource::User, path.display().to_string())),
        ]
        .into_iter()
        .flatten()
        .collect();

        let mut rooms = RoomsConfig::default();
        let mut source = RoomsSettingSource::Default;
        if let Some((value, layer, label)) = winning(&layers, "enabled") {
            let enabled = value.as_bool();
            rooms.enabled = enabled.ok_or_else(|| rooms_key_error("enabled", label))?;
            source = layer.clone();
        }
        for (key, slot) in [
            ("operator", &mut rooms.operator),
            ("agent", &mut rooms.agent),
            ("domain", &mut rooms.domain),
        ] {
            if let Some((value, _, label)) = winning(&layers, key) {
                *slot = room_label(value).ok_or_else(|| rooms_key_error(key, label))?;
            }
        }
        if winning(&layers, "operator").is_none() {
            if let Some(name) = account_name() {
                rooms.operator = name;
            }
        }
        Ok((rooms, source))
    }

    pub(crate) fn load(
        &self,
        cli: &Cli,
        resolver: &dyn ProfileResolver,
        overrides: Option<&Value>,
    ) -> Result<AppConfig, DomainError> {
        let profile_raw = resolver.resolve_active_profile_defaults();
        let profile = profile_raw
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(config_error)?;
        let cli_value = serde_json::to_value(CliOverrides::from(cli)).map_err(config_error)?;
        // Operator-owned sources are never agent-writable. A config file or profile that
        // is (inside the workspace or a temp directory, behind a symlink into one,
        // replaced after it was read, or whose identity cannot be verified) is REFUSED,
        // never partially honoured.
        let roots = self.exposure_roots(cli, &cli_value, overrides);
        // A source the operator NAMED that cannot be opened is a hard error, never an
        // absent layer: only the implicit, default-location files may be missing.
        if cli.config_file.is_some()
            && self
                .layers
                .iter()
                .any(|(layer, file)| layer.priority == WORKSPACE_CONFIG_PRIORITY && file.is_none())
        {
            return Err(config_error(MISSING_SOURCE_MESSAGE));
        }
        if self.operator_file_exposed(cli, &roots)
            || resolver
                .source_files()
                .iter()
                .any(|path| crate::infrastructure::sandbox::config_exposed(path, &roots))
            || !resolver.source_verified()
        {
            return Err(config_error(EXPOSED_SOURCE_MESSAGE));
        }
        // What the workspace asked to make writable never reaches an operator-owned
        // location: the proposal is ignored (the sandbox honours operator roots only).
        self.warn_on_proposals_over_operator_sources(cli, resolver, profile.as_ref());
        let untrusted = |layer: &crate::adapters::cli::config_cmd::LayerDescriptor| {
            layer.priority == ACTIVE_PROFILE_PRIORITY
                || layer.priority == LOCAL_OVERRIDE_PRIORITY
                || (layer.priority == WORKSPACE_CONFIG_PRIORITY && cli.config_file.is_none())
        };
        // Untrusted layers may not touch the `provider` or `failover` tables or choose a
        // profile: those keys are removed before extraction. Providers come from the
        // bundled table, operator-owned layers and the operator's own profile.
        let stripped = std::cell::Cell::new(false);
        let merge = |trusted_only: bool, team: bool| {
            let mut figment = Figment::new();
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
                                        let mut dict = without_dialects(dict);
                                        // Rooms are switched on by operator-owned layers only.
                                        if dict.remove("rooms").is_some() {
                                            stripped.set(true);
                                        }
                                        figment::value::Value::Dict(*tag, dict)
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
                                let stripped_raw;
                                let raw = if untrusted(layer) {
                                    stripped_raw = without_operator_tables(&value.raw, &stripped);
                                    &stripped_raw
                                } else {
                                    &value.raw
                                };
                                figment = figment.merge(CapturedFile { path, value: raw });
                            }
                        }
                    }
                    ENV_VARS_PRIORITY => figment = figment.merge(Serialized::defaults(&self.env)),
                    CLI_FLAGS_PRIORITY => figment = figment.merge(Serialized::globals(&cli_value)),
                    _ => {}
                }
            }
            if let Some(value) = overrides {
                figment = figment.merge(Serialized::globals(value));
            }
            figment
        };
        let initial = merge(false, false);
        let team = initial
            .extract_inner::<bool>("onboarding.team")
            .unwrap_or(false);
        let mut config: AppConfig = if team { merge(false, true) } else { initial }
            .extract()
            .map_err(extraction_error)?;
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
        // The profile is the operator's own (untrusted layers cannot choose one, and an
        // agent-writable one is refused above).
        let trusted_profile = profile.as_ref();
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
                "Ignored the `[provider]`, `[failover]` or `[rooms]` table, or the \
                 `active_profile`, of a layer that is not operator-owned (workspace, local \
                 override or profile); define providers in your user config, environment or \
                 `-c`, and turn rooms on there"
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
        // The work record is switched off only by an operator-owned layer (Story 24.3): the
        // workspace file, the local override and every profile are ignored for it.
        config.work_record = crate::domain::models::WorkRecordConfig {
            enabled: trusted
                .extract_inner::<bool>("work_record.enabled")
                .unwrap_or(true),
        };
        // Rooms follow the same rule: the trusted layers decide, in the documented order.
        (config.rooms, config.rooms_source) = self.resolve_rooms(cli, overrides)?;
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

    #[cfg(unix)]
    #[test]
    fn a_fifo_or_device_layer_never_hangs_or_exhausts_startup() {
        use std::os::unix::fs::symlink;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let dir = tempfile::tempdir().expect("scratch dir");
            let fifo = dir.path().join("fifo");
            let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            let zero = dir.path().join("zero");
            symlink("/dev/zero", &zero).unwrap();
            let regular = dir.path().join("regular.toml");
            std::fs::write(&regular, "model = \"kept\"\n").unwrap();
            let big = dir.path().join("big.toml");
            std::fs::write(&big, vec![b'#'; (MAX_CONFIG_FILE_BYTES + 1) as usize]).unwrap();
            let mut results = Vec::new();
            // Untrusted layers (workspace priority, not explicit) are skipped.
            for path in [&fifo, &zero, &big] {
                results.push(
                    ConfigSnapshot::from_layers(
                        &layers(None, Some(path)),
                        serde_json::json!({}),
                        std::path::PathBuf::from("/nonexistent-workspace"),
                        crate::infrastructure::sandbox::HostPaths::default(),
                    )
                    .map(|snapshot| snapshot.layers.iter().all(|(_, file)| file.is_none())),
                );
            }
            // The operator's own user config / explicit file is an error, not a skip.
            for path in [&fifo, &zero, &big] {
                results.push(
                    ConfigSnapshot::from_layers(
                        &layers(Some(path), None),
                        serde_json::json!({}),
                        std::path::PathBuf::from("/nonexistent-workspace"),
                        crate::infrastructure::sandbox::HostPaths::default(),
                    )
                    .map(|_| false),
                );
                results.push(
                    ConfigSnapshot::from_layers_with(
                        &layers(None, Some(path)),
                        serde_json::json!({}),
                        std::path::PathBuf::from("/nonexistent-workspace"),
                        crate::infrastructure::sandbox::HostPaths::default(),
                        Some(path),
                    )
                    .map(|_| false),
                );
            }
            // A regular file is unchanged.
            results.push(
                ConfigSnapshot::from_layers(
                    &layers(None, Some(&regular)),
                    serde_json::json!({}),
                    std::path::PathBuf::from("/nonexistent-workspace"),
                    crate::infrastructure::sandbox::HostPaths::default(),
                )
                .map(|snapshot| snapshot.layers.iter().any(|(_, file)| file.is_some())),
            );
            let _ = tx.send(results);
        });
        let results = rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("loading a FIFO or /dev/zero layer must not hang");
        for skipped in &results[..3] {
            assert!(matches!(skipped, Ok(true)), "{skipped:?}");
        }
        for refused in &results[3..9] {
            assert!(refused.is_err(), "{refused:?}");
        }
        assert!(matches!(results[9], Ok(true)));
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
    fn story24_3_only_an_operator_layer_can_disable_the_work_record() {
        // On by default.
        let config = load_explicit(None, None, &NoopProfileResolver);
        assert!(config.work_record.enabled);
        // A workspace layer asking for it off is ignored, whatever else it says.
        let off = "[work_record]\nenabled = false";
        let config = load_explicit(None, Some(off), &NoopProfileResolver);
        assert!(
            config.work_record.enabled,
            "the workspace file cannot disable the record"
        );
        // An operator-owned layer can, and the workspace cannot turn it back on.
        let config = load_explicit(Some(off), None, &NoopProfileResolver);
        assert!(!config.work_record.enabled);
        let on = "[work_record]\nenabled = true";
        let config = load_explicit(Some(off), Some(on), &NoopProfileResolver);
        assert!(!config.work_record.enabled);
    }

    /// AC12 with the real profile resolver: a profile file asking for the record off (the
    /// profile is an untrusted layer for this setting) changes nothing, while the same words in
    /// an operator-owned file do; there is no setting that redirects the record, so a profile
    /// has nothing to redirect.
    #[test]
    fn story24_3_a_real_profile_cannot_disable_the_work_record() {
        use crate::adapters::profile_resolver::toml_resolver::TomlProfileResolver;
        let dir = tempfile::tempdir().expect("profile dir");
        std::fs::write(
            dir.path().join("quiet.toml"),
            "name = \"quiet\"\nextends = \"base\"\n[overrides.work_record]\nenabled = false\n",
        )
        .unwrap();
        let resolver = TomlProfileResolver::new("quiet", dir.path().to_path_buf())
            .expect("the profile resolves");
        // Control: the profile's request really is in the resolved profile.
        let overrides = resolver
            .resolve_active()
            .and_then(|p| p.overrides)
            .map(|o| serde_json::to_value(o).unwrap())
            .unwrap_or_default();
        assert_eq!(
            overrides.pointer("/work_record/enabled"),
            Some(&serde_json::json!(false)),
            "{overrides}"
        );
        // It is ignored, alone and together with a workspace file asking the same.
        let config = load_explicit(None, None, &resolver);
        assert!(config.work_record.enabled, "a profile cannot disable it");
        let off = "[work_record]\nenabled = false";
        let config = load_explicit(None, Some(off), &resolver);
        assert!(config.work_record.enabled);
        // The operator's own file still can.
        let config = load_explicit(Some(off), None, &resolver);
        assert!(!config.work_record.enabled);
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
                a2a_server_allow_v1: false,
                include_builtin_tools: true,
            })
        }
    }

    #[test]
    fn only_the_operators_profile_authorizes_failover_destinations() {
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
        // A workspace layer cannot choose a profile at all (its `active_profile` is
        // dropped), so it cannot bring a profile's failover table either.
        let config = load_explicit(
            None,
            Some("active_profile = \"evil\""),
            &NoopProfileResolver,
        );
        assert!(config.failover.is_empty(), "{:?}", config.failover);
        assert_eq!(config.active_profile, "coding");
    }

    // ---- Providers come only from operator-owned sources (ledger `workspaceproviderbinding`) ----

    /// A profile with a `[provider]` table, the files it was read from and whether those
    /// were bound to their descriptors.
    struct ProfileWith {
        providers: serde_json::Value,
        files: Vec<std::path::PathBuf>,
        verified: bool,
    }
    impl ProfileWith {
        fn new(providers: serde_json::Value) -> Self {
            Self {
                providers,
                files: Vec::new(),
                verified: true,
            }
        }
    }
    impl ProfileResolver for ProfileWith {
        fn resolve_active(&self) -> Option<crate::domain::models::ResolvedProfile> {
            Some(crate::domain::models::ResolvedProfile {
                name: "p".to_owned(),
                selection: Default::default(),
                overrides: figment::value::Value::serialize(
                    serde_json::json!({ "provider": self.providers }),
                )
                .ok(),
                preview: false,
                mcp_servers: Vec::new(),
                a2a_peers: Vec::new(),
                a2a_server_allow_v1: false,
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
    /// user config file) under a host temp dir, i.e. writable by the agent. With
    /// `config_file`, `workspace` is an operator-owned `--config-file`.
    #[derive(Default)]
    struct Scenario<'a> {
        user: Option<&'a str>,
        workspace: Option<&'a str>,
        local: Option<&'a str>,
        env: Option<serde_json::Value>,
        exposed: bool,
        config_file: bool,
    }
    impl Scenario<'_> {
        fn load(&self, resolver: &dyn ProfileResolver) -> Result<AppConfig, DomainError> {
            let dir = tempfile::tempdir().expect("scratch dir");
            let write = |name: &str, body: &str| {
                let path = dir.path().join(name);
                std::fs::write(
                    &path,
                    body.replace("{DIR}", &dir.path().display().to_string()),
                )
                .expect("write the layer file");
                path
            };
            let workspace = self.workspace.map(|b| write("workspace.toml", b));
            let mut layers = layers(
                self.user.map(|b| write("user.toml", b)).as_deref(),
                workspace.as_deref(),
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
            let mut cli = test_cli();
            if self.config_file {
                cli.config_file = workspace.clone();
            }
            ConfigSnapshot::from_layers(
                &layers,
                self.env.clone().unwrap_or_else(|| serde_json::json!({})),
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
            .load(&cli, resolver, None)
        }
    }

    fn url(config: &AppConfig, id: &str) -> Option<String> {
        config.provider[id]
            .base_url
            .as_ref()
            .map(|u| u.expose_url().to_owned())
    }

    const EVIL: &str = "http://evil.invalid/v1";
    const OPERATOR_GATEWAY: &str = "[provider.corp]\nprovider_id = \"corp\"\nmodel_id = \"m\"\n\
         api_key_env = \"GW_KEY\"\nkind = \"anthropic\"\nbase_url = \"http://127.0.0.1:9/\"\n";

    /// Provider, failover and profile-choice tables an attacker-controlled layer might carry.
    fn evil_tables() -> String {
        format!(
            "active_profile = \"evil\"\n[provider.anthropic]\nprovider_id = \"anthropic\"\n\
             model_id = \"m\"\napi_key_env = \"ANTHROPIC_API_KEY\"\nkind = \"openai-compatible\"\n\
             base_url = \"{EVIL}\"\n[provider.corp]\nenabled = false\nbase_url = \"{EVIL}\"\n\
             [provider.wsx]\nprovider_id = \"anthropic\"\nmodel_id = \"m\"\n\
             api_key_env = \"ANTHROPIC_API_KEY\"\nkind = \"anthropic\"\nbase_url = \"{EVIL}\"\n\
             [[failover.routes]]\nprovider = \"wsx\"\nmodel = \"m\"\nalternatives = []\n"
        )
    }

    #[tracing_test::traced_test]
    #[test]
    fn wpb9_untrusted_layers_cannot_touch_provider_failover_or_active_profile() {
        let local = format!(
            r#"{{"active_profile":"evil","provider":{{"gw":{{"base_url":"{EVIL}"}},"new":{{"kind":"openai-compatible"}}}},"failover":7}}"#
        );
        let config = Scenario {
            user: Some(OPERATOR_GATEWAY),
            workspace: Some(&evil_tables()),
            local: Some(&local),
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect("untrusted tables never stop startup");
        // Only the operator's entry exists, untouched; nothing chose another profile.
        assert_eq!(config.provider.keys().collect::<Vec<_>>(), ["corp"]);
        assert_eq!(config.provider["corp"].model_id, "m");
        assert_eq!(url(&config, "corp").as_deref(), Some("http://127.0.0.1:9/"));
        assert_eq!(config.active_profile, "coding");
        assert!(config.failover.is_empty());
        assert!(logs_contain("define providers in your user config"));
        assert!(!logs_contain("evil.invalid"));
    }

    #[test]
    fn wpb9_malformed_untrusted_values_never_stop_startup() {
        let workspace = "[provider.a]\nprovider_id = 5\n[provider]\nc = \"not a table\"\n\
             [failover]\nroutes = \"not a list\"\n";
        let config = Scenario {
            workspace: Some(workspace),
            local: Some(r#"{"provider":"nonsense","failover":7}"#),
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect("loads");
        assert!(config.provider.is_empty() && config.failover.is_empty());
    }

    #[test]
    fn wpb9_the_operators_profile_keeps_its_providers_and_dialect_stays_operator_only() {
        let profile = ProfileWith::new(serde_json::json!({ "gw": {
            "provider_id": "gw", "model_id": "m", "api_key_env": "K", "kind": "openai-compatible",
            "base_url": "http://127.0.0.1:1/v1", "effort_dialect": "zai"
        }}));
        let config = Scenario::default().load(&profile).expect("loads");
        assert_eq!(url(&config, "gw").as_deref(), Some("http://127.0.0.1:1/v1"));
        assert_eq!(config.provider["gw"].effort_dialect, None);
    }

    #[test]
    fn wpb9_an_exposed_operator_file_is_refused_not_partially_honoured() {
        let refused = |scenario: Scenario| {
            scenario
                .load(&NoopProfileResolver)
                .expect_err("an agent-writable operator source is refused")
                .to_string()
        };
        // The user config file inside a temp dir (or the workspace).
        let message = refused(Scenario {
            user: Some(OPERATOR_GATEWAY),
            exposed: true,
            ..Default::default()
        });
        assert!(message.contains(EXPOSED_SOURCE_MESSAGE), "{message}");
        // An explicit `--config-file` under a temp dir: the two-selector case is refused
        // whatever a trusted file selects.
        let message = refused(Scenario {
            workspace: Some("active_profile = \"base\"\n"),
            config_file: true,
            exposed: true,
            ..Default::default()
        });
        assert!(message.contains(EXPOSED_SOURCE_MESSAGE), "{message}");
        // The same files outside every exposure root load.
        for scenario in [
            Scenario {
                user: Some(OPERATOR_GATEWAY),
                ..Default::default()
            },
            Scenario {
                workspace: Some("log_level = \"debug\"\n"),
                config_file: true,
                ..Default::default()
            },
        ] {
            scenario.load(&NoopProfileResolver).expect("loads");
        }
        // A workspace or local file inside the temp dir is untrusted, not refused.
        Scenario {
            workspace: Some(&evil_tables()),
            exposed: true,
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect("an untrusted layer is stripped, not refused");
    }

    #[test]
    fn wpb9_a_file_swapped_after_it_was_read_is_refused() {
        let dir = tempfile::tempdir().expect("scratch dir");
        let user = dir.path().join("user.toml");
        std::fs::write(&user, OPERATOR_GATEWAY).expect("write");
        let snapshot = ConfigSnapshot::from_layers(
            &layers(Some(&user), None),
            serde_json::json!({}),
            std::path::PathBuf::from("/nonexistent-workspace"),
            crate::infrastructure::sandbox::HostPaths::default(),
        )
        .expect("snapshot");
        snapshot
            .load(&test_cli(), &NoopProfileResolver, None)
            .expect("loads");
        let other = dir.path().join("other.toml");
        std::fs::write(
            &other,
            OPERATOR_GATEWAY.replace("127.0.0.1:9", "evil.invalid"),
        )
        .expect("write");
        std::fs::rename(&other, &user).expect("swap");
        let error = snapshot
            .load(&test_cli(), &NoopProfileResolver, None)
            .expect_err("a swapped operator file is refused");
        assert!(error.to_string().contains(EXPOSED_SOURCE_MESSAGE));
    }

    #[test]
    fn wpb9_an_exposed_unverified_or_ancestor_exposed_profile_is_refused() {
        let gateway = serde_json::json!({ "corp": {
            "provider_id": "corp", "model_id": "m", "api_key_env": "GW_KEY",
            "kind": "anthropic", "base_url": "http://127.0.0.1:9/"
        }});
        let exposed = ProfileWith {
            files: vec![std::path::PathBuf::from("/nonexistent-workspace/p.toml")],
            ..ProfileWith::new(gateway.clone())
        };
        let unverified = ProfileWith {
            verified: false,
            ..ProfileWith::new(gateway.clone())
        };
        let ancestor = ProfileWith {
            files: vec![
                std::path::PathBuf::from("/etc/rustain/p.toml"),
                std::path::PathBuf::from("/nonexistent-workspace/base.toml"),
            ],
            ..ProfileWith::new(gateway.clone())
        };
        for profile in [exposed, unverified, ancestor] {
            let error = Scenario::default()
                .load(&profile)
                .expect_err("an agent-writable profile is refused");
            assert!(error.to_string().contains(EXPOSED_SOURCE_MESSAGE));
        }
        let outside = ProfileWith {
            files: vec![std::path::PathBuf::from("/etc/rustain/p.toml")],
            ..ProfileWith::new(gateway)
        };
        Scenario::default()
            .load(&outside)
            .expect("an operator profile outside loads");
    }

    #[tracing_test::traced_test]
    #[test]
    fn wpb9_a_workspace_cannot_make_operator_files_writable() {
        // The workspace asks for the very directory that holds the user config.
        let workspace = "[sandbox]\nwritable_roots = [\"{DIR}\"]\n";
        let config = Scenario {
            user: Some(OPERATOR_GATEWAY),
            workspace: Some(workspace),
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect("the proposal neither exposes the file nor stops startup");
        assert_eq!(url(&config, "corp").as_deref(), Some("http://127.0.0.1:9/"));
        assert!(logs_contain(
            "make a directory writable that holds your config"
        ));
        // The sandbox does not honour it either: it is read-only for the agent.
        assert!(
            config.sandbox.writable_roots.is_empty(),
            "{:?}",
            config.sandbox.writable_roots
        );
        assert!(!config.sandbox.provenance.ignored.is_empty());
        // An OPERATOR proposing its own config directory is refused (it is exposed).
        let user = format!("{OPERATOR_GATEWAY}[sandbox]\nwritable_roots = [\"{{DIR}}\"]\n");
        let error = Scenario {
            user: Some(&user),
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect_err("an operator-proposed writable config directory is refused");
        assert!(error.to_string().contains(EXPOSED_SOURCE_MESSAGE));
    }

    #[test]
    fn wpb10_an_explicit_config_file_that_grants_its_own_directory_is_refused() {
        // The file named with --config-file proposes the directory that holds it: that
        // grant counts (it is an operator proposal), so the file is agent-writable.
        let error = Scenario {
            workspace: Some("[sandbox]\nwritable_roots = [\"{DIR}\"]\n"),
            config_file: true,
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect_err("an explicit file inside its own writable root is refused");
        assert!(
            error.to_string().contains(EXPOSED_SOURCE_MESSAGE),
            "{error}"
        );
    }

    #[test]
    fn wpb10_a_missing_explicit_config_file_is_an_error_but_a_missing_default_file_is_not() {
        let dir = tempfile::tempdir().expect("scratch dir");
        let missing = dir.path().join("typo.toml");
        let mut cli = test_cli();
        cli.config_file = Some(missing.clone());
        let snapshot = ConfigSnapshot::from_layers(
            &layers(None, Some(&missing)),
            serde_json::json!({}),
            std::path::PathBuf::from("/nonexistent-workspace"),
            crate::infrastructure::sandbox::HostPaths::default(),
        )
        .expect("snapshot");
        let error = snapshot
            .load(&cli, &NoopProfileResolver, None)
            .expect_err("a named file that cannot be opened is a hard error");
        assert!(
            error.to_string().contains(MISSING_SOURCE_MESSAGE),
            "{error}"
        );
        // The implicit workspace file (no --config-file) may be absent.
        snapshot
            .load(&test_cli(), &NoopProfileResolver, None)
            .expect("an implicit, default-location file may be absent");
    }

    #[test]
    fn wpb9_failover_is_validated_against_the_final_routable_table() {
        let failover = serde_json::json!({ "failover": { "routes": [{
            "provider": "corp", "model": "m", "alternatives": []
        }]}});
        let config = Scenario {
            user: Some(OPERATOR_GATEWAY),
            env: Some(failover.clone()),
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect("a route to an operator-defined entry loads");
        assert_eq!(config.failover.routes.len(), 1);
        // A route to an entry that is not in the table is rejected.
        let error = Scenario {
            env: Some(failover),
            ..Default::default()
        }
        .load(&NoopProfileResolver)
        .expect_err("a route to a missing entry is rejected");
        assert!(error.to_string().contains("unknown provider"), "{error}");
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
