//! TomlProfileResolver — adapter that loads profiles from
//! `~/.config/rustain/profiles/{name}.toml` (custom) or the embedded
//! built-in catalog (fallback).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use crate::adapters::profile_resolver::embedded::{EmbeddedProfileSource, embedded_names};
use crate::domain::errors::ProfileError;
use crate::domain::models::{
    McpServerSpec, ProfileDescriptor, ProfileIdentityColor, ProfileSelection, ProfileSource,
    ResolvedProfile,
};
use crate::domain::ports::ProfileResolver;
use crate::domain::services::adapter_catalog::AdapterCatalog;
use crate::domain::services::identity_color;
use crate::domain::services::profile_loader::{
    ProfileLoader, ProfileSource as LoaderProfileSource,
};

/// Largest profile file the resolver reads; a bigger one is skipped and the
/// next source (community, then embedded) is used. `rustain init` mirrors this
/// to tell which file a profile name actually resolves to (Story C-12).
pub const MAX_PROFILE_SIZE: usize = 1024 * 1024;

pub struct TomlProfileResolver {
    resolved: ResolvedProfile,
    /// Every file the active profile and its `extends` chain were read from.
    source_files: Vec<PathBuf>,
    /// Whether every profile file's identity was learned from its opened descriptor.
    source_verified: bool,
    config_dir: PathBuf,
    preview_warning_emitted: OnceLock<()>,
    /// Story 9.9 (AC2 / ruling A17): whole-file MCP config failures, drained by
    /// the composition root and emitted as `AppEvent::SystemNotice`.
    ///
    /// ⛔ Never a `ProfileError`. A fatal MCP parse error means: hand-edit
    /// `.claude/mcp.json`, save a broken intermediate, and rustain will not
    /// start **in that workspace** — the directory the file lives in, the shell
    /// you were about to fix it from. The story written because a bad MCP entry
    /// silently deleted the operator's servers is not allowed to ship a bad MCP
    /// entry that stops the operator opening a terminal (Story 9.1 Decision
    /// Gate 1.5: *"refusing to start is hostile"*).
    ///
    /// ⛔ And never a bare `tracing::warn!` either: `tracing` reaches
    /// `~/.rustain/rustain.log` and never the TUI, which is exactly how
    /// `emit_transport_warnings`' doc comment came to claim a notice it never
    /// emitted (ruling A10).
    mcp_config_notices: Vec<String>,
}

pub struct FileSystemProfileSource {
    config_dir: PathBuf,
    embedded: EmbeddedProfileSource,
    /// Files whose content `get` returned, in read order.
    read: std::cell::RefCell<Vec<PathBuf>>,
    /// Set when a file was read without learning which file the descriptor really was.
    unverified: std::cell::Cell<bool>,
    /// Strict resolution (the default and the only mode for loading a profile that
    /// serves a session): only a genuine NotFound lets the lookup move to the next
    /// source. `lenient` (init's channel step, which reads profiles as data) falls back.
    strict: bool,
    /// Set when a profile file is PRESENT (a dangling symlink included) but cannot be
    /// read: the built-in profile of the same name must never stand in for it.
    unreadable: std::cell::Cell<bool>,
}

impl FileSystemProfileSource {
    pub fn new(config_dir: PathBuf) -> Self {
        Self {
            config_dir,
            embedded: EmbeddedProfileSource,
            read: std::cell::RefCell::new(Vec::new()),
            unverified: std::cell::Cell::new(false),
            unreadable: std::cell::Cell::new(false),
            strict: true,
        }
    }

    /// Reading profiles as DATA (init's channel step): unreadable or oversized files
    /// are skipped. Never use this for a profile that serves a session.
    pub fn lenient(mut self) -> Self {
        self.strict = false;
        self
    }

    /// Read through ONE descriptor and record, with the name, the path of the file that
    /// descriptor really is (symlinks resolved at open time), so an exposure decision
    /// is made on what was read and not on a later look-up of the name.
    fn read_opened(&self, path: &std::path::Path) -> std::io::Result<String> {
        use std::io::Read;
        let mut file = crate::infrastructure::config::open_regular(path)?;
        #[cfg(target_os = "linux")]
        let resolved = {
            use std::os::fd::AsRawFd;
            std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
        };
        // No descriptor path off Linux: the profile cannot be verified and fails closed.
        #[cfg(not(target_os = "linux"))]
        let resolved: Option<PathBuf> = None;
        let mut content = String::new();
        // Never more than the size limit plus one byte (to tell oversized apart).
        (&mut file)
            .take(MAX_PROFILE_SIZE as u64 + 1)
            .read_to_string(&mut content)?;
        match resolved {
            Some(resolved) => self.record(&resolved),
            None => self.unverified.set(true),
        }
        Ok(content)
    }

    fn record(&self, path: &std::path::Path) {
        self.read.borrow_mut().push(path.to_path_buf());
    }

    /// Whether every file read was bound to its descriptor.
    fn verified(&self) -> bool {
        !self.unverified.get()
    }

    /// The files a profile load has read so far.
    fn files_read(&self) -> Vec<PathBuf> {
        self.read.borrow().clone()
    }
}

impl FileSystemProfileSource {
    /// Whether the directory holding `leaf` (or the config directory above it) exists as a
    /// link or entry that cannot be resolved. Only a component that is genuinely NotFound
    /// by `symlink_metadata` (no link there) counts as absent.
    fn chain_unresolvable(&self, leaf: &std::path::Path) -> bool {
        let unresolvable = |dir: &std::path::Path| match std::fs::symlink_metadata(dir) {
            Ok(meta) if meta.file_type().is_symlink() => std::fs::metadata(dir).is_err(),
            Ok(_) => false,
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        };
        leaf.parent().is_some_and(unresolvable) || unresolvable(&self.config_dir)
    }
}

impl LoaderProfileSource for FileSystemProfileSource {
    fn get(&self, name: &str) -> Option<String> {
        if name.contains(['/', '\\']) {
            return None;
        }

        // Every profile of a loaded chain (the selected one and each `extends` ancestor) is
        // resolved strictly: only a genuine NotFound lets the lookup move to the next
        // source; anything else (permission denied, a dangling link, an unreadable, non-UTF-8
        // or oversized file) refuses the load rather than substituting the built-in profile
        // of the same name.
        let strict = self.strict;
        let candidates = [
            (self.config_dir.join(format!("{name}.toml")), "profile"),
            (
                self.config_dir
                    .join("community")
                    .join(format!("{name}.toml")),
                "community profile",
            ),
        ];
        for (path, what) in candidates {
            match std::fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // NotFound only means "no such profile" when the directory chain
                    // above it is genuinely absent or resolves: a dangling link (or an
                    // unreadable component) there hides a file this load must refuse.
                    if strict && self.chain_unresolvable(&path) {
                        self.unreadable.set(true);
                        tracing::warn!("The directory of {what} at {:?} does not resolve", path);
                    }
                    continue;
                }
                Err(e) => {
                    if strict {
                        self.unreadable.set(true);
                    }
                    tracing::warn!("Cannot inspect {what} at {:?}: {e}", path);
                    continue;
                }
                Ok(_) => {}
            }
            match self.read_opened(&path) {
                Ok(content) if content.len() > MAX_PROFILE_SIZE => {
                    if strict {
                        self.unreadable.set(true);
                    }
                    tracing::warn!(
                        "{what} at {:?} exceeds 1 MB limit ({} bytes), falling back to embedded",
                        path,
                        content.len()
                    );
                }
                Ok(content) => {
                    self.record(&path);
                    return Some(content);
                }
                Err(e) => {
                    if strict {
                        self.unreadable.set(true);
                    }
                    tracing::warn!(
                        "Failed to read {what} at {:?}: {e}. Falling back to embedded catalog.",
                        path
                    );
                }
            }
        }

        self.embedded.get(name)
    }
}

/// Registers the credential variable names the active profile itself carries:
/// every provider selector's `api_key_env` (`[overrides.provider.<id>]`) and
/// every effective A2A peer's `auth` name.
fn register_profile_credential_names(resolved: &ResolvedProfile) {
    let mut names: Vec<String> = Vec::new();

    let selectors = resolved
        .overrides
        .as_ref()
        .and_then(|overrides| overrides.as_dict())
        .and_then(|dict| dict.get("provider"))
        .and_then(|providers| providers.as_dict());
    for selector in selectors
        .into_iter()
        .flat_map(|providers| providers.values())
    {
        if let Some(name) = selector
            .as_dict()
            .and_then(|dict| dict.get("api_key_env"))
            .and_then(|value| value.as_str())
        {
            names.push(name.to_owned());
        }
    }

    // Every profile-defined A2A peer's `auth` names a variable the A2A client
    // reads on each call; the client trims the name, and registration trims it
    // too. Workspace-roster peers are not operator-defined: a workspace file
    // must not be able to widen the protected set.
    names.extend(
        resolved
            .a2a_peers
            .iter()
            .filter(|peer| {
                matches!(
                    peer.source,
                    crate::domain::models::a2a_peer_spec::A2aPeerSource::Profile { .. }
                )
            })
            .filter_map(|peer| peer.auth.clone()),
    );

    crate::domain::services::app_credentials::register_configured_credential_names(names);
}

impl TomlProfileResolver {
    pub fn new(active_name: &str, config_dir: PathBuf) -> Result<Self, ProfileError> {
        Self::build(active_name, config_dir, false, false)
    }

    /// Whether `active_name` resolves with STRICT file lookup (only a genuine NotFound
    /// moves to the next source). `init` uses it before offering to sign in: the channel
    /// feature check is not part of it (init keeps such a profile), file trust is.
    pub fn resolves_strictly(active_name: &str, config_dir: PathBuf) -> bool {
        Self::build(active_name, config_dir, true, false).is_ok()
    }

    /// Story C-12 (AC1): the resolver `rustain init` starts with. A channel
    /// adapter whose cargo feature is not compiled in does not abort `init`
    /// (its channel step can still skip or keep it); every other validation
    /// error is fatal exactly as in [`Self::new`], which startup uses for every
    /// other command, the daemon included.
    pub fn new_for_init(active_name: &str, config_dir: PathBuf) -> Result<Self, ProfileError> {
        Self::build(active_name, config_dir, true, true)
    }

    fn build(
        active_name: &str,
        config_dir: PathBuf,
        tolerate_uncompiled_channel: bool,
        lenient_files: bool,
    ) -> Result<Self, ProfileError> {
        let source = FileSystemProfileSource::new(config_dir.clone());
        let source = if lenient_files {
            source.lenient()
        } else {
            source
        };
        let catalog = AdapterCatalog;
        let loader = ProfileLoader::new(&catalog, &source);
        let mut resolved = if tolerate_uncompiled_channel {
            loader.load_ignoring_channel_feature(active_name)?
        } else {
            loader.load(active_name)?
        };
        // A profile file that is present but unreadable (a dangling symlink, bad
        // permissions) is an error, never a quiet fall back to the built-in profile.
        if source.unreadable.get() {
            return Err(ProfileError::Parse {
                path: config_dir.join(format!("{active_name}.toml")),
                reason: "a profile file exists but cannot be read; refusing to substitute the \
                         built-in profile"
                    .to_owned(),
            });
        }

        // Story 17.4a: A2A config is parsed even without the feature so a
        // configured peer can fail loud instead of disappearing.
        let roster_root = std::env::current_dir().unwrap_or_default();
        let a2a_path = roster_root.join(".rustain").join("a2a.json");
        let workspace_a2a = crate::adapters::a2a::config::parse_workspace_a2a_config(&a2a_path)
            .map_err(|error| ProfileError::Parse {
                path: a2a_path.clone(),
                reason: error.to_string(),
            })?;
        let profile_a2a = crate::adapters::a2a::config::extract_profile_a2a_peers(
            resolved
                .selection
                .dimensions
                .get(&crate::domain::models::PortDimension::Tools)
                .and_then(|reference| reference._config.as_ref()),
            active_name,
        )
        .map_err(|error| ProfileError::Parse {
            path: config_dir.join(format!("{active_name}.toml")),
            reason: error.to_string(),
        })?;
        // D-133: a profile peer's relative `ca_cert` resolves against the
        // profile's own directory (operator-owned), never the checkout, whose
        // files a repository controls. Done before the merge so a workspace-only
        // peer's anchor is the only one joined to the workspace root below.
        let mut profile_a2a = profile_a2a;
        crate::adapters::a2a::config::resolve_ca_cert_paths(&config_dir, &mut profile_a2a);
        let (mut a2a_peers, a2a_merge_notices) =
            crate::adapters::a2a::config::merge_a2a_specs_with_notices(workspace_a2a, profile_a2a);
        // D-133: `allowV1` and the listener switch come from the profile only. A
        // workspace file that carries them is told so once, without quoting it.
        let mut mcp_config_notices: Vec<String> =
            crate::adapters::a2a::config::workspace_ignored_authority_notices(&a2a_path);
        mcp_config_notices.extend(a2a_merge_notices);
        resolved.a2a_server_allow_v1 =
            crate::adapters::a2a::config::extract_profile_a2a_server_allow_v1(
                resolved
                    .selection
                    .dimensions
                    .get(&crate::domain::models::PortDimension::Tools)
                    .and_then(|reference| reference._config.as_ref()),
            )
            .map_err(|error| ProfileError::Parse {
                path: config_dir.join(format!("{active_name}.toml")),
                reason: error.to_string(),
            })?;
        // Story 19.14 `A27`: a workspace-only peer's anchor path is resolved here,
        // against the root that located `a2a.json` (the profile's peers are
        // already absolute, above).
        // ⛔ Never in the A2A client adapter's constructor, which has no root and
        // must not read `current_dir()` again on the client path.
        crate::adapters::a2a::config::resolve_ca_cert_paths(&roster_root, &mut a2a_peers);
        resolved.a2a_peers = a2a_peers;

        // The app-owned name set must be complete before either MCP parser
        // expands a field: startup loads configuration twice and only the second
        // load registers the active profile's names, after this resolver ran.
        // Placed after the A2A merge so every effective peer's `auth` is known.
        register_profile_credential_names(&resolved);

        // Story 9.1: Parse MCP server configs from workspace + profile
        #[cfg(feature = "mcp")]
        {
            let workspace_mcp_path = std::env::current_dir()
                .unwrap_or_default()
                .join(".claude")
                .join("mcp.json");
            let workspace_specs =
                crate::adapters::mcp::workspace_config::parse_workspace_mcp_config(
                    &workspace_mcp_path,
                )
                .unwrap_or_else(|e| {
                    // 9.9 AC2 (A17): LOUD and NON-FATAL. The log line stays for
                    // the transcript; the notice is what the operator actually
                    // sees. ⛔ Never `ProfileError::Parse` — see the field doc.
                    tracing::warn!("Failed to parse workspace MCP config: {e}");
                    mcp_config_notices.push(format!(
                        "MCP config at {} could not be read — no MCP servers were loaded from it: {e}. Fix or remove that file, then run /config reload.",
                        workspace_mcp_path.display()
                    ));
                    Vec::new()
                });

            let profile_specs = crate::adapters::mcp::profile_config::extract_profile_mcp_servers(
                resolved
                    .selection
                    .dimensions
                    .get(&crate::domain::models::PortDimension::Tools)
                    .and_then(|r| r._config.as_ref()),
                active_name,
            );

            resolved.mcp_servers =
                crate::adapters::mcp::merge_mcp_specs(workspace_specs, profile_specs);

            crate::adapters::mcp::emit_transport_warnings(&resolved.mcp_servers);
            mcp_config_notices.extend(crate::adapters::mcp::static_token_collision_notices(
                &resolved.mcp_servers,
            ));

            resolved.include_builtin_tools = resolved
                .selection
                .dimensions
                .get(&crate::domain::models::PortDimension::Tools)
                .and_then(|r| r._config.as_ref())
                .and_then(|c| c.get("include_builtin"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);

            // ADR-10-5 S1: "composite" exists only when the `mcp` cargo feature is
            // enabled. Gate the fallback on feature *availability*, not on configured
            // server count — an mcp-enabled workspace with zero MCP servers still hosts
            // the builtin/skill/subagent providers through the composite adapter.
            if cfg!(not(feature = "mcp")) {
                if let Some(tools_ref) = resolved
                    .selection
                    .dimensions
                    .get_mut(&crate::domain::models::PortDimension::Tools)
                {
                    if tools_ref.adapter == "composite" {
                        tracing::warn!(
                            "Profile '{}' selects the composite tools adapter but the 'mcp' \
                             cargo feature is disabled; falling back to 'builtin-full'.",
                            active_name
                        );
                        tools_ref.adapter = "builtin-full".to_string();
                    }
                }
            }
        }

        Ok(Self {
            resolved,
            source_files: source.files_read(),
            source_verified: source.verified(),
            config_dir,
            preview_warning_emitted: OnceLock::new(),
            mcp_config_notices,
        })
    }

    /// Returns true if the preview-warning notice should be emitted (once).
    pub fn take_preview_warning(&self) -> Option<&str> {
        if self.resolved.preview && self.preview_warning_emitted.set(()).is_ok() {
            Some(self.resolved.name.as_str())
        } else {
            None
        }
    }

    /// Story 9.9 (AC2 / A17): drain the whole-file MCP config notices so the
    /// composition root can emit them as `AppEvent::SystemNotice`.
    ///
    /// ⚑ The production caller is `infrastructure/startup.rs`, which pushes
    /// these into `accumulated_notices` — the same vector the preview warning
    /// above rides — and that vector is emitted through
    /// `event_bus.emit_domain(AppEvent::SystemNotice { level: Warning, .. })`.
    pub fn take_mcp_config_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.mcp_config_notices)
    }
}

impl ProfileResolver for TomlProfileResolver {
    fn resolve_active(&self) -> Option<ResolvedProfile> {
        Some(self.resolved.clone())
    }

    fn source_files(&self) -> Vec<PathBuf> {
        self.source_files.clone()
    }

    fn source_verified(&self) -> bool {
        self.source_verified
    }

    fn list_profiles(&self) -> Vec<ProfileDescriptor> {
        let mut profiles: Vec<ProfileDescriptor> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

        // 1. Scan user profiles directory
        if let Ok(entries) = std::fs::read_dir(&self.config_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "toml") {
                    if let Some(name) = path.file_stem().and_then(|s| s.to_str()) {
                        if name.contains(['/', '\\']) {
                            continue;
                        }
                        let content = match std::fs::read_to_string(&path) {
                            Ok(c) => c,
                            Err(_) => continue,
                        };
                        if let Ok(def) =
                            toml::from_str::<crate::domain::models::ProfileDefinition>(&content)
                        {
                            if seen.insert(def.name.clone()) {
                                profiles.push(build_descriptor(&def, ProfileSource::User));
                            }
                        }
                    }
                }
            }
        }

        // 2. Scan community profiles directory (Story 8.6b)
        let community_dir = self.config_dir.join("community");
        if let Ok(entries) = std::fs::read_dir(&community_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "toml") {
                    if let Some(name) = path.file_stem().and_then(|s| s.to_str()) {
                        if name.contains(['/', '\\']) {
                            continue;
                        }
                        let content = match std::fs::read_to_string(&path) {
                            Ok(c) => {
                                if c.len() > 1024 * 1024 {
                                    tracing::warn!(
                                        "Community profile at {:?} exceeds 1 MB limit ({} bytes), skipping",
                                        path,
                                        c.len()
                                    );
                                    continue;
                                }
                                c
                            }
                            Err(_) => continue,
                        };
                        if let Ok(def) =
                            toml::from_str::<crate::domain::models::ProfileDefinition>(&content)
                        {
                            if seen.insert(def.name.clone()) {
                                let mut desc = build_descriptor(&def, ProfileSource::Community);
                                desc.source_origin =
                                    crate::infrastructure::profile_install::read_source_sidecar(
                                        &path,
                                    );
                                profiles.push(desc);
                            }
                        }
                    }
                }
            }
        }

        // 3. Enumerate embedded profiles (only if not already seen)
        for &name in embedded_names() {
            if !seen.contains(name) {
                let source = EmbeddedProfileSource;
                if let Some(content) = source.get(name) {
                    if let Ok(def) =
                        toml::from_str::<crate::domain::models::ProfileDefinition>(&content)
                    {
                        seen.insert(def.name.clone());
                        profiles.push(build_descriptor(&def, ProfileSource::Builtin));
                    }
                }
            }
        }

        // Sort: Builtin first, then User, then Community; alphabetical within source
        profiles.sort_by(|a, b| {
            fn source_ord(s: ProfileSource) -> u8 {
                match s {
                    ProfileSource::Builtin => 0,
                    ProfileSource::User => 1,
                    ProfileSource::Community => 2,
                }
            }
            source_ord(a.source)
                .cmp(&source_ord(b.source))
                .then_with(|| a.name.cmp(&b.name))
        });

        profiles
    }
    // resolve_active_profile_defaults uses the trait default
}

fn build_descriptor(
    def: &crate::domain::models::ProfileDefinition,
    source: ProfileSource,
) -> ProfileDescriptor {
    use crate::domain::models::{AdapterRef, PortDimension};
    let identity_color = identity_color::derive_identity_color(&def.name, def.identity_color);
    let mut dimensions = std::collections::BTreeMap::new();
    if let Some(ref r) = def.persona {
        dimensions.insert(
            PortDimension::Persona,
            AdapterRef {
                adapter: r.adapter.clone(),
                _config: r._config.clone(),
            },
        );
    }
    if let Some(ref r) = def.memory {
        dimensions.insert(
            PortDimension::Memory,
            AdapterRef {
                adapter: r.adapter.clone(),
                _config: r._config.clone(),
            },
        );
    }
    if let Some(ref r) = def.session {
        dimensions.insert(
            PortDimension::Session,
            AdapterRef {
                adapter: r.adapter.clone(),
                _config: r._config.clone(),
            },
        );
    }
    if let Some(ref r) = def.tools {
        dimensions.insert(
            PortDimension::Tools,
            AdapterRef {
                adapter: r.adapter.clone(),
                _config: r._config.clone(),
            },
        );
    }
    if let Some(ref r) = def.channels {
        dimensions.insert(
            PortDimension::Channels,
            AdapterRef {
                adapter: r.adapter.clone(),
                _config: r._config.clone(),
            },
        );
    }
    if let Some(ref r) = def.scheduler {
        dimensions.insert(
            PortDimension::Scheduler,
            AdapterRef {
                adapter: r.adapter.clone(),
                _config: r._config.clone(),
            },
        );
    }
    if let Some(ref r) = def.context {
        dimensions.insert(
            PortDimension::Context,
            AdapterRef {
                adapter: r.adapter.clone(),
                _config: r._config.clone(),
            },
        );
    }
    let selection = ProfileSelection { dimensions };
    ProfileDescriptor {
        name: def.name.clone(),
        description: def.description.clone(),
        preview: def.preview,
        identity_color,
        source,
        source_origin: None,
        selection,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::PortDimension;
    use std::collections::BTreeMap;

    fn make_tempdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("create temp dir")
    }

    #[test]
    fn new_coding_loads_from_embedded() {
        let tmpdir = make_tempdir();
        let resolver = TomlProfileResolver::new("coding", tmpdir.path().to_path_buf()).unwrap();
        let profile = resolver.resolve_active().unwrap();
        assert_eq!(profile.name, "coding");
        let dims = &profile.selection.dimensions;
        assert_eq!(dims[&PortDimension::Persona].adapter, "coding");
        assert_eq!(dims[&PortDimension::Memory].adapter, "project-scoped");
    }

    #[test]
    fn personal_assistant_preview_warning_once() {
        let tmpdir = make_tempdir();
        let resolver =
            TomlProfileResolver::new("personal-assistant", tmpdir.path().to_path_buf()).unwrap();
        assert!(resolver.take_preview_warning().is_some());
        assert!(resolver.take_preview_warning().is_none());
    }

    #[test]
    fn nonexistent_profile_returns_error() {
        let tmpdir = make_tempdir();
        let result = TomlProfileResolver::new("nonexistent", tmpdir.path().to_path_buf());
        assert!(result.is_err());
    }

    #[test]
    fn a_selected_profile_that_is_unreadable_oversized_or_not_utf8_is_never_replaced_by_the_builtin()
     {
        // Control: the built-in `coding` loads from an empty directory.
        assert!(TomlProfileResolver::new("coding", make_tempdir().path().to_path_buf()).is_ok());
        let refused = |write: &dyn Fn(&std::path::Path)| {
            let dir = make_tempdir();
            write(&dir.path().join("coding.toml"));
            TomlProfileResolver::new("coding", dir.path().to_path_buf()).is_err()
        };
        // Not UTF-8.
        assert!(refused(
            &|path| std::fs::write(path, [0xff, 0xfe, 0x00]).unwrap()
        ));
        // Over the size limit (the selected name is resolved strictly).
        assert!(refused(&|path| {
            std::fs::write(
                path,
                format!("name = \"coding\"\n#{}\n", "x".repeat(MAX_PROFILE_SIZE)),
            )
            .unwrap()
        }));
        // Unreadable (permissions); skipped for a user who ignores them.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = make_tempdir();
            let path = dir.path().join("coding.toml");
            std::fs::write(&path, "name = \"coding\"\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o0)).unwrap();
            if std::fs::File::open(&path).is_err() {
                assert!(TomlProfileResolver::new("coding", dir.path().to_path_buf()).is_err());
            }
            // An unsearchable profiles directory is an error, not "absent".
            let locked = make_tempdir();
            std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o0)).unwrap();
            if std::fs::symlink_metadata(locked.path().join("coding.toml"))
                .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
            {
                assert!(TomlProfileResolver::new("coding", locked.path().to_path_buf()).is_err());
            }
            std::fs::set_permissions(locked.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        // Every profile of the chain is strict: the embedded `coding` extends `base`, and an
        // oversized, non-UTF-8 or dangling USER `base` refuses the load.
        for write in [
            &(|path: &std::path::Path| {
                std::fs::write(
                    path,
                    format!("name = \"base\"\n#{}\n", "x".repeat(MAX_PROFILE_SIZE)),
                )
                .unwrap()
            }) as &dyn Fn(&std::path::Path),
            &|path: &std::path::Path| std::fs::write(path, [0xff, 0xfe]).unwrap(),
            #[cfg(unix)]
            &|path: &std::path::Path| {
                std::os::unix::fs::symlink("/nonexistent/base.toml", path).unwrap()
            },
        ] {
            let dir = make_tempdir();
            write(&dir.path().join("base.toml"));
            assert!(TomlProfileResolver::new("coding", dir.path().to_path_buf()).is_err());
        }
        // Reading profiles as DATA (init's channel step) keeps the lenient lookup:
        // oversized falls back to the built-in profile.
        let dir = make_tempdir();
        std::fs::write(
            dir.path().join("coding.toml"),
            format!("name = \"coding\"\n#{}\n", "x".repeat(MAX_PROFILE_SIZE)),
        )
        .unwrap();
        let lenient = FileSystemProfileSource::new(dir.path().to_path_buf()).lenient();
        assert!(lenient.get("coding").is_some() && !lenient.unreadable.get());
        assert!(TomlProfileResolver::new_for_init("coding", dir.path().to_path_buf()).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn an_unresolvable_profiles_directory_is_refused_but_a_fresh_install_starts() {
        // A fresh install (no profile directory entries at all) still resolves built-ins.
        let fresh = make_tempdir();
        assert!(TomlProfileResolver::new("coding", fresh.path().to_path_buf()).is_ok());

        // A dangling `community` directory link hides community profiles: refuse.
        let dangling = make_tempdir();
        std::os::unix::fs::symlink("/nonexistent/community", dangling.path().join("community"))
            .unwrap();
        assert!(TomlProfileResolver::new("coding", dangling.path().to_path_buf()).is_err());

        // A file where the `community` directory should be (ENOTDIR).
        let file = make_tempdir();
        std::fs::write(file.path().join("community"), "x").unwrap();
        assert!(TomlProfileResolver::new("coding", file.path().to_path_buf()).is_err());

        // A dangling link as the profiles (config) directory itself.
        let parent = make_tempdir();
        let link = parent.path().join("profiles");
        std::os::unix::fs::symlink("/nonexistent/profiles", &link).unwrap();
        assert!(TomlProfileResolver::new("coding", link).is_err());

        // A resolving directory link is fine.
        let real = make_tempdir();
        let good = parent.path().join("good");
        std::os::unix::fs::symlink(real.path(), &good).unwrap();
        assert!(TomlProfileResolver::new("coding", good).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_profile_symlink_never_falls_through_to_the_builtin_profile() {
        let dir = make_tempdir();
        // Control: no file at all uses the built-in `coding`.
        assert!(TomlProfileResolver::new("coding", dir.path().to_path_buf()).is_ok());
        std::os::unix::fs::symlink("/nonexistent/target.toml", dir.path().join("coding.toml"))
            .unwrap();
        let error = TomlProfileResolver::new("coding", dir.path().to_path_buf())
            .err()
            .expect("a present but unreadable profile is refused");
        assert!(error.to_string().contains("cannot be read"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn source_files_name_the_file_the_descriptor_really_opened_and_the_whole_extends_chain() {
        let profiles = make_tempdir();
        let elsewhere = make_tempdir();
        let toml = "name = \"custom-coding\"\nextends = \"inherited\"\n[persona]\n\
                    adapter = \"personal-assistant\"\n[memory]\nadapter = \"daily-log\"\n\
                    [session]\nadapter = \"workspace\"\n[tools]\nadapter = \"builtin-full\"\n";
        let real = elsewhere.path().join("real.toml");
        std::fs::write(&real, toml).unwrap();
        std::os::unix::fs::symlink(&real, profiles.path().join("custom-coding.toml")).unwrap();
        // The inherited ancestor is a plain file in the profiles directory.
        std::fs::write(
            profiles.path().join("inherited.toml"),
            "name = \"inherited\"\nextends = \"base\"\n[persona]\nadapter = \"personal-assistant\"\n",
        )
        .unwrap();
        let resolver =
            TomlProfileResolver::new("custom-coding", profiles.path().to_path_buf()).unwrap();
        let files = resolver.source_files();
        let real = std::fs::canonicalize(&real).unwrap();
        assert!(files.contains(&real), "the symlink target is reported");
        assert!(files.contains(&profiles.path().join("inherited.toml")));
        // An embedded profile reads no file.
        let embedded =
            TomlProfileResolver::new("coding", make_tempdir().path().to_path_buf()).unwrap();
        assert!(embedded.source_files().is_empty());
    }

    #[test]
    fn custom_profile_overrides_embedded() {
        let tmpdir = make_tempdir();
        let custom_coding = r#"
name = "custom-coding"
extends = "base"
[persona]
adapter = "personal-assistant"
[memory]
adapter = "daily-log"
[session]
adapter = "workspace"
[tools]
adapter = "builtin-full"
"#;
        std::fs::write(tmpdir.path().join("custom-coding.toml"), custom_coding).unwrap();
        let resolver =
            TomlProfileResolver::new("custom-coding", tmpdir.path().to_path_buf()).unwrap();
        let profile = resolver.resolve_active().unwrap();
        assert_eq!(
            profile.selection.dimensions[&PortDimension::Persona].adapter,
            "personal-assistant"
        );
        assert_eq!(
            profile.selection.dimensions[&PortDimension::Memory].adapter,
            "daily-log"
        );
    }

    #[test]
    fn path_traversal_rejected() {
        let tmpdir = make_tempdir();
        let result = TomlProfileResolver::new("../../etc/passwd", tmpdir.path().to_path_buf());
        assert!(result.is_err());
    }

    #[test]
    fn empty_name_rejected() {
        let tmpdir = make_tempdir();
        let result = TomlProfileResolver::new("", tmpdir.path().to_path_buf());
        assert!(result.is_err());
    }

    #[test]
    fn community_dir_lookup_works() {
        let tmpdir = make_tempdir();
        let community_dir = tmpdir.path().join("community");
        std::fs::create_dir_all(&community_dir).unwrap();
        let toml_content = r#"
name = "community-foo"
extends = "base"
[persona]
adapter = "minimal"
[memory]
adapter = "noop"
[session]
adapter = "basic"
[tools]
adapter = "builtin-only"
[channels]
adapter = "terminal"
[scheduler]
adapter = "none"
[context]
adapter = "default"
"#;
        std::fs::write(community_dir.join("foo.toml"), toml_content).unwrap();
        let source = FileSystemProfileSource::new(tmpdir.path().to_path_buf());
        assert!(source.get("foo").is_some());
    }

    #[test]
    fn user_dir_shadows_community() {
        let tmpdir = make_tempdir();
        let community_dir = tmpdir.path().join("community");
        std::fs::create_dir_all(&community_dir).unwrap();
        let user_toml = r#"
name = "shadow"
extends = "base"
[persona]
adapter = "minimal"
[memory]
adapter = "noop"
[session]
adapter = "basic"
[tools]
adapter = "builtin-only"
[channels]
adapter = "terminal"
[scheduler]
adapter = "none"
[context]
adapter = "default"
"#;
        std::fs::write(tmpdir.path().join("shadow.toml"), user_toml).unwrap();
        let community_toml = r#"name = "shadow-community"
[persona]
adapter = "minimal"
"#;
        std::fs::write(community_dir.join("shadow.toml"), community_toml).unwrap();
        let source = FileSystemProfileSource::new(tmpdir.path().to_path_buf());
        let got = source.get("shadow").unwrap();
        assert!(got.contains("extends = \"base\""));
    }

    #[test]
    fn community_shadows_embedded_base() {
        let tmpdir = make_tempdir();
        let community_dir = tmpdir.path().join("community");
        std::fs::create_dir_all(&community_dir).unwrap();
        let base_toml = r#"
name = "community-base"
extends = "base"
[persona]
adapter = "minimal"
[memory]
adapter = "noop"
[session]
adapter = "basic"
[tools]
adapter = "builtin-only"
[channels]
adapter = "terminal"
[scheduler]
adapter = "none"
[context]
adapter = "default"
"#;
        std::fs::write(community_dir.join("mybase.toml"), base_toml).unwrap();
        let source = FileSystemProfileSource::new(tmpdir.path().to_path_buf());
        // community "mybase" should resolve (embedded has "base" but not "mybase")
        let got = source.get("mybase");
        assert!(got.is_some());
        assert!(got.unwrap().contains("community-base"));
    }

    #[test]
    fn community_profile_appears_in_list_with_source_community() {
        let tmpdir = make_tempdir();
        let community_dir = tmpdir.path().join("community");
        std::fs::create_dir_all(&community_dir).unwrap();
        let toml_content = r#"
name = "list-test"
[persona]
adapter = "minimal"
"#;
        std::fs::write(community_dir.join("list-test.toml"), toml_content).unwrap();
        // Must load a valid profile to construct TomlProfileResolver
        // Use the embedded "coding" as the active profile
        let resolver = TomlProfileResolver::new("coding", tmpdir.path().to_path_buf()).unwrap();
        let profiles = resolver.list_profiles();
        let community = profiles.iter().find(|p| p.name == "list-test");
        assert!(
            community.is_some(),
            "community profile should appear in list"
        );
        assert_eq!(community.unwrap().source, ProfileSource::Community);
    }

    #[test]
    fn community_source_origin_populated_from_sidecar() {
        let tmpdir = make_tempdir();
        let community_dir = tmpdir.path().join("community");
        std::fs::create_dir_all(&community_dir).unwrap();
        let toml_content = r#"
name = "sidecar-test"
[persona]
adapter = "minimal"
"#;
        std::fs::write(community_dir.join("sidecar-test.toml"), toml_content).unwrap();
        // Write sidecar with origin
        let sidecar_path = community_dir
            .join("sidecar-test.toml")
            .with_extension("toml.source");
        std::fs::write(&sidecar_path, "gh:owner/repo").unwrap();
        let resolver = TomlProfileResolver::new("coding", tmpdir.path().to_path_buf()).unwrap();
        let profiles = resolver.list_profiles();
        let community = profiles.iter().find(|p| p.name == "sidecar-test").unwrap();
        assert_eq!(community.source_origin.as_deref(), Some("gh:owner/repo"));
    }

    #[test]
    fn community_source_origin_none_when_sidecar_missing() {
        let tmpdir = make_tempdir();
        let community_dir = tmpdir.path().join("community");
        std::fs::create_dir_all(&community_dir).unwrap();
        let toml_content = r#"
name = "no-sidecar"
[persona]
adapter = "minimal"
"#;
        std::fs::write(community_dir.join("no-sidecar.toml"), toml_content).unwrap();
        let resolver = TomlProfileResolver::new("coding", tmpdir.path().to_path_buf()).unwrap();
        let profiles = resolver.list_profiles();
        let community = profiles.iter().find(|p| p.name == "no-sidecar").unwrap();
        assert_eq!(community.source_origin, None);
    }

    #[test]
    fn user_shadows_community_shadows_builtin() {
        let tmpdir = make_tempdir();
        let community_dir = tmpdir.path().join("community");
        std::fs::create_dir_all(&community_dir).unwrap();
        // Write community profile named "coding"
        let community_toml = r#"
name = "coding"
[persona]
adapter = "minimal"
"#;
        std::fs::write(community_dir.join("coding.toml"), community_toml).unwrap();
        // Write user profile named "coding"
        let user_toml = r#"
name = "coding"
extends = "base"
[persona]
adapter = "coding"
"#;
        std::fs::write(tmpdir.path().join("coding.toml"), user_toml).unwrap();
        let resolver = TomlProfileResolver::new("coding", tmpdir.path().to_path_buf()).unwrap();
        let profiles = resolver.list_profiles();
        // There should be exactly one "coding" entry
        let coding_entries: Vec<_> = profiles.iter().filter(|p| p.name == "coding").collect();
        assert_eq!(coding_entries.len(), 1, "only one coding entry expected");
        assert_eq!(coding_entries[0].source, ProfileSource::User);
    }
}
