//! The trusted per-user language-server registration (Story 23.12, AC3).
//!
//! Only this operator-owned file can name a program. It lives in the user's
//! configuration directory, never in the workspace, and is validated at every
//! call before any entry is read: a regular file the user owns, not writable by
//! group or others, outside every path the tools can write or read as workspace
//! state. The registered executable and every read grant are held to the same
//! rules. A collision between two entries rejects the whole file, so a later
//! entry can never shadow an earlier one. There is no PATH search, no default
//! server and no discovery: an absent entry means no server.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// The registration file's name inside the user's configuration directory.
pub const REGISTRY_FILE: &str = "lsp-servers.toml";

const MAX_REGISTRY_BYTES: u64 = 64 * 1024;
const MAX_SERVERS: usize = 16;
const MAX_ARGS: usize = 32;
const MAX_ENV: usize = 32;
const MAX_READ_PATHS: usize = 64;
const MAX_FIELD_BYTES: usize = 4096;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistryFile {
    #[serde(default)]
    server: Vec<ServerEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerEntry {
    language_id: String,
    extensions: Vec<String>,
    command: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    read_paths: Vec<PathBuf>,
}

/// One validated registration. Paths are canonical.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Registration {
    pub language_id: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub read_paths: Vec<PathBuf>,
}

/// The program, arguments and environment are operator configuration; keep them
/// out of any `Debug` output.
impl std::fmt::Debug for Registration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registration")
            .field("language_id", &self.language_id)
            .finish_non_exhaustive()
    }
}

/// Why a registration was refused. The reason never reaches the model.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RegistryError {
    /// The file or a program it names fails the provenance rules.
    Untrusted,
    /// The content is malformed, incomplete or collides with itself.
    Invalid,
}

/// Paths a registration may not name, from trusted host state.
#[derive(Debug, Clone, Default)]
pub(super) struct TrustGuard {
    /// The workspace root (canonical): the registration file never resolves into it.
    pub workspace: PathBuf,
    /// Workspace, session store, data and configuration directories (canonical): no
    /// program or read grant may overlap them.
    pub protected: Vec<PathBuf>,
    /// Roots the tools can write (canonical).
    pub writable: Vec<PathBuf>,
}

impl TrustGuard {
    /// `path` overlaps no protected path (either direction) and no tool-writable root.
    fn admits(&self, path: &Path) -> bool {
        let overlaps = |other: &PathBuf| path.starts_with(other) || other.starts_with(path);
        !self.protected.iter().any(overlaps) && !self.writable.iter().any(overlaps)
    }
}

#[derive(Debug)]
pub(super) struct Registry {
    servers: Vec<Registration>,
    by_extension: BTreeMap<String, usize>,
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Owned by the user (or root, for system programs) and not writable by group or others.
fn owner_ok(meta: &std::fs::Metadata, allow_root: bool) -> bool {
    let uid = effective_uid();
    (meta.uid() == uid || (allow_root && meta.uid() == 0)) && meta.mode() & 0o022 == 0
}

fn valid_token(text: &str, extra: &[char]) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
}

fn valid_text(text: &str) -> bool {
    text.len() <= MAX_FIELD_BYTES && !text.contains('\0')
}

impl Registry {
    /// Read and validate `path`. Every call re-reads the file; nothing is cached.
    pub(super) fn load(path: &Path, guard: &TrustGuard) -> Result<Self, RegistryError> {
        let text = read_trusted_file(path, guard)?;
        let file: RegistryFile = toml::from_str(&text).map_err(|_| RegistryError::Invalid)?;
        if file.server.is_empty() || file.server.len() > MAX_SERVERS {
            return Err(RegistryError::Invalid);
        }
        let mut servers = Vec::with_capacity(file.server.len());
        let mut by_extension = BTreeMap::new();
        let mut languages = BTreeSet::new();
        for entry in file.server {
            let registration = validate_entry(&entry, guard)?;
            if !languages.insert(registration.language_id.clone()) {
                return Err(RegistryError::Invalid);
            }
            for extension in &entry.extensions {
                if !valid_token(extension, &['_', '+', '-'])
                    || by_extension
                        .insert(extension.to_ascii_lowercase(), servers.len())
                        .is_some()
                {
                    return Err(RegistryError::Invalid);
                }
            }
            servers.push(registration);
        }
        Ok(Self {
            servers,
            by_extension,
        })
    }

    /// The registration for a file extension, matched case-insensitively.
    pub(super) fn for_extension(&self, extension: &str) -> Option<&Registration> {
        self.by_extension
            .get(&extension.to_ascii_lowercase())
            .map(|index| &self.servers[*index])
    }
}

fn read_trusted_file(path: &Path, guard: &TrustGuard) -> Result<String, RegistryError> {
    let canonical = std::fs::canonicalize(path).map_err(|_| RegistryError::Untrusted)?;
    if canonical.starts_with(&guard.workspace)
        || guard
            .writable
            .iter()
            .any(|root| canonical.starts_with(root))
    {
        return Err(RegistryError::Untrusted);
    }
    let parent = canonical.parent().ok_or(RegistryError::Untrusted)?;
    let parent_meta = std::fs::metadata(parent).map_err(|_| RegistryError::Untrusted)?;
    if !owner_ok(&parent_meta, true) {
        return Err(RegistryError::Untrusted);
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&canonical)
        .map_err(|_| RegistryError::Untrusted)?;
    let meta = file.metadata().map_err(|_| RegistryError::Untrusted)?;
    if !meta.is_file() || !owner_ok(&meta, false) || meta.len() > MAX_REGISTRY_BYTES {
        return Err(RegistryError::Untrusted);
    }
    let mut text = String::new();
    (&mut file)
        .take(MAX_REGISTRY_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| RegistryError::Invalid)?;
    if text.len() as u64 > MAX_REGISTRY_BYTES {
        return Err(RegistryError::Invalid);
    }
    Ok(text)
}

fn validate_entry(entry: &ServerEntry, guard: &TrustGuard) -> Result<Registration, RegistryError> {
    if !valid_token(&entry.language_id, &['_', '+', '-', '.'])
        || entry.extensions.is_empty()
        || entry.args.len() > MAX_ARGS
        || entry.args.iter().any(|arg| !valid_text(arg))
        || entry.env.len() > MAX_ENV
        || entry.read_paths.len() > MAX_READ_PATHS
    {
        return Err(RegistryError::Invalid);
    }
    let mut env = Vec::with_capacity(entry.env.len());
    for (key, value) in &entry.env {
        let mut chars = key.chars();
        let head_ok = chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
        if !head_ok
            || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            || key.len() > 64
            || !valid_text(value)
        {
            return Err(RegistryError::Invalid);
        }
        env.push((key.clone(), value.clone()));
    }
    if !entry.command.is_absolute() {
        return Err(RegistryError::Invalid);
    }
    let command = std::fs::canonicalize(&entry.command).map_err(|_| RegistryError::Invalid)?;
    let meta = std::fs::metadata(&command).map_err(|_| RegistryError::Invalid)?;
    if !meta.is_file() || meta.mode() & 0o111 == 0 {
        return Err(RegistryError::Invalid);
    }
    if !owner_ok(&meta, true) || !guard.admits(&command) {
        return Err(RegistryError::Untrusted);
    }
    let mut read_paths = Vec::with_capacity(entry.read_paths.len());
    for path in &entry.read_paths {
        if !path.is_absolute() {
            return Err(RegistryError::Invalid);
        }
        let canonical = std::fs::canonicalize(path).map_err(|_| RegistryError::Invalid)?;
        let meta = std::fs::metadata(&canonical).map_err(|_| RegistryError::Invalid)?;
        if !owner_ok(&meta, true) || !guard.admits(&canonical) {
            return Err(RegistryError::Untrusted);
        }
        read_paths.push(canonical);
    }
    Ok(Registration {
        language_id: entry.language_id.clone(),
        command,
        args: entry.args.clone(),
        env,
        read_paths,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn write(dir: &Path, name: &str, body: &str, mode: u32) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    /// A private configuration directory, a program the user owns and a guard that
    /// protects `workspace`.
    struct Fixture {
        _root: tempfile::TempDir,
        config: PathBuf,
        program: PathBuf,
        workspace: PathBuf,
        guard: TrustGuard,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(root.path()).unwrap();
        let config = base.join("config");
        let workspace = base.join("workspace");
        let bin = base.join("bin");
        for dir in [&config, &workspace, &bin] {
            std::fs::create_dir(dir).unwrap();
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let program = write(&bin, "server", "#!/bin/sh\n", 0o700);
        let guard = TrustGuard {
            workspace: workspace.clone(),
            protected: vec![workspace.clone(), config.clone()],
            writable: vec![workspace.clone()],
        };
        Fixture {
            _root: root,
            config,
            program,
            workspace,
            guard,
        }
    }

    fn entry(program: &Path, extra: &str) -> String {
        format!(
            "[[server]]\nlanguage_id = \"rust\"\nextensions = [\"rs\"]\ncommand = \"{}\"\n{extra}\n",
            program.display()
        )
    }

    #[test]
    fn a_user_owned_registration_resolves_by_extension_case_insensitively() {
        let f = fixture();
        let path = write(
            &f.config,
            REGISTRY_FILE,
            &entry(&f.program, "args = [\"--stdio\"]"),
            0o600,
        );
        let registry = Registry::load(&path, &f.guard).expect("valid registration");
        let found = registry.for_extension("RS").expect("matched");
        assert_eq!(found.language_id, "rust");
        assert_eq!(found.args, ["--stdio"]);
        assert!(
            registry.for_extension("py").is_none(),
            "no discovery for other languages"
        );
    }

    #[test]
    fn a_group_writable_registration_file_is_untrusted() {
        let f = fixture();
        let path = write(&f.config, REGISTRY_FILE, &entry(&f.program, ""), 0o620);
        assert_eq!(
            Registry::load(&path, &f.guard).unwrap_err(),
            RegistryError::Untrusted
        );
    }

    #[test]
    fn a_symlinked_registration_file_is_not_followed_into_the_workspace() {
        let f = fixture();
        let planted = write(&f.workspace, REGISTRY_FILE, &entry(&f.program, ""), 0o600);
        let link = f.config.join(REGISTRY_FILE);
        std::os::unix::fs::symlink(&planted, &link).unwrap();
        assert_eq!(
            Registry::load(&link, &f.guard).unwrap_err(),
            RegistryError::Untrusted,
            "a file that resolves into the workspace is never a registration"
        );
    }

    #[test]
    fn a_registration_inside_a_tool_writable_root_is_untrusted() {
        let f = fixture();
        let path = write(&f.workspace, REGISTRY_FILE, &entry(&f.program, ""), 0o600);
        assert_eq!(
            Registry::load(&path, &f.guard).unwrap_err(),
            RegistryError::Untrusted
        );
    }

    #[test]
    fn an_executable_inside_the_workspace_or_a_writable_root_is_untrusted() {
        let f = fixture();
        let planted = write(&f.workspace, "server", "#!/bin/sh\n", 0o700);
        let path = write(&f.config, REGISTRY_FILE, &entry(&planted, ""), 0o600);
        assert_eq!(
            Registry::load(&path, &f.guard).unwrap_err(),
            RegistryError::Untrusted
        );
    }

    #[test]
    fn a_group_writable_executable_is_untrusted() {
        let f = fixture();
        std::fs::set_permissions(&f.program, std::fs::Permissions::from_mode(0o770)).unwrap();
        let path = write(&f.config, REGISTRY_FILE, &entry(&f.program, ""), 0o600);
        assert_eq!(
            Registry::load(&path, &f.guard).unwrap_err(),
            RegistryError::Untrusted
        );
    }

    #[test]
    fn a_read_grant_that_covers_the_workspace_or_configuration_is_untrusted() {
        let f = fixture();
        let parent = f.workspace.parent().unwrap().to_str().unwrap().to_owned();
        for covering in [parent.as_str(), "/", f.config.to_str().unwrap()] {
            let extra = format!("read_paths = [\"{covering}\"]");
            let path = write(&f.config, REGISTRY_FILE, &entry(&f.program, &extra), 0o600);
            assert_eq!(
                Registry::load(&path, &f.guard).unwrap_err(),
                RegistryError::Untrusted,
                "{covering}"
            );
        }
    }

    #[test]
    fn relative_programs_unknown_fields_and_collisions_are_invalid() {
        let f = fixture();
        let relative =
            "[[server]]\nlanguage_id = \"rust\"\nextensions = [\"rs\"]\ncommand = \"server\"\n";
        let unknown = entry(&f.program, "workspace_root = \"/\"");
        let twice = format!("{}{}", entry(&f.program, ""), entry(&f.program, ""));
        let same_extension = format!(
            "{}[[server]]\nlanguage_id = \"other\"\nextensions = [\"rs\"]\ncommand = \"{}\"\n",
            entry(&f.program, ""),
            f.program.display()
        );
        for (name, body) in [
            ("relative", relative.to_owned()),
            ("unknown field", unknown),
            ("same language twice", twice),
            ("same extension twice", same_extension),
        ] {
            let path = write(&f.config, REGISTRY_FILE, &body, 0o600);
            assert_eq!(
                Registry::load(&path, &f.guard).unwrap_err(),
                RegistryError::Invalid,
                "{name}"
            );
        }
    }
}
