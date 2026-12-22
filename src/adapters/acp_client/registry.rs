//! The operator-owned registration of external ACP agents (Story 24.5, ADR-24-5-01).
//!
//! Only this file can name a program a team spoke may launch. It lives in the user's
//! configuration directory, never in the workspace, and every launch validates it again
//! before any entry is read: a regular file the user owns, not writable by group or others,
//! outside every path the tools can write or read as workspace state. The executable and
//! every read grant are validated as *objects* (descriptor walk, device and inode recorded,
//! executable content pinned by SHA-256), exactly as the language-server registry does, on
//! the shared `trusted_fs` primitives. There is no PATH search, no default agent, no
//! discovery and no shell: an absent entry means no external agent.
//!
//! The peer's environment is empty plus the literal `env` entries of its own registration.
//! An entry that names a credential-looking variable is refused: Rustain has no host-enforced
//! cost ceiling for an external agent, so a paid route is never admitted (ADR-24-5-01 §2).
//! Capabilities (`fs_read`, `fs_write`, `terminal`) are independent and default to absent.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::adapters::trusted_fs::{
    TrustedObject, Untrusted, executable_digest, open_at, open_trusted_object, owner_ok,
    walk_to_parent,
};

/// The registration file's name inside the user's configuration directory.
pub const REGISTRY_FILE: &str = "acp-agents.toml";

const MAX_REGISTRY_BYTES: u64 = 64 * 1024;
const MAX_AGENTS: usize = 16;
const MAX_ARGS: usize = 32;
const MAX_READ_PATHS: usize = 64;
const MAX_ENV: usize = 16;
const MAX_FIELD_BYTES: usize = 4096;
/// The default and the ceiling of one attempt's wall-clock allowance.
const DEFAULT_RUNTIME: Duration = Duration::from_secs(600);
const MAX_RUNTIME: Duration = Duration::from_secs(3600);
/// The default and the ceiling of the teardown bound (cancel to reaped).
const DEFAULT_TEARDOWN: Duration = Duration::from_secs(5);
const MAX_TEARDOWN: Duration = Duration::from_secs(30);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistryFile {
    #[serde(default)]
    agent: Vec<AgentEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentEntry {
    name: String,
    command: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    read_paths: Vec<PathBuf>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    fs_read: bool,
    #[serde(default)]
    fs_write: bool,
    #[serde(default)]
    terminal: bool,
    #[serde(default)]
    max_runtime_secs: Option<u64>,
    #[serde(default)]
    teardown_secs: Option<u64>,
}

/// What the peer may ask the host for. Permission requests are always mediated; these are
/// the negotiation bits only, and each is independent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Grants {
    pub fs_read: bool,
    pub fs_write: bool,
    pub terminal: bool,
}

/// One validated registration.
#[derive(Clone, PartialEq, Eq)]
pub struct AgentProfile {
    pub name: String,
    pub(crate) command: TrustedObject,
    pub(crate) args: Vec<String>,
    pub(crate) read_paths: Vec<TrustedObject>,
    pub(crate) env: Vec<(String, String)>,
    pub grants: Grants,
    /// The wall-clock allowance of one attempt.
    pub deadline: Duration,
    /// How long cancellation may take to reap the peer and its descendants.
    pub teardown: Duration,
}

/// The program, arguments and environment are operator configuration; keep them out of any
/// `Debug` output.
impl std::fmt::Debug for AgentProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentProfile")
            .field("name", &self.name)
            .field("grants", &self.grants)
            .finish_non_exhaustive()
    }
}

/// Why a profile was refused. The reason never reaches the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileError {
    /// No registration file, or no entry of that name: no external agent.
    Unknown,
    /// The file or a program it names fails the provenance rules.
    Untrusted,
    /// The content is malformed, incomplete or collides with itself.
    Invalid,
    /// The entry names a credential-looking variable: no host-enforceable cost ceiling exists.
    PaidRoute,
}

impl std::fmt::Display for ProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unknown => "no such external agent is registered",
            Self::Untrusted => "the external-agent registration is not trusted",
            Self::Invalid => "the external-agent registration is invalid",
            Self::PaidRoute => {
                "the external agent names a credential: no host-enforced cost ceiling exists"
            }
        })
    }
}

impl From<Untrusted> for ProfileError {
    fn from(_: Untrusted) -> Self {
        Self::Untrusted
    }
}

/// Paths a registration may not name, from trusted host state.
#[derive(Debug, Clone, Default)]
pub struct TrustGuard {
    /// The workspace root (canonical): the registration file never resolves into it.
    pub workspace: PathBuf,
    /// Workspace, session store, data and configuration directories (canonical): no program
    /// or read grant may overlap them.
    pub protected: Vec<PathBuf>,
    /// Roots the tools can write (canonical).
    pub writable: Vec<PathBuf>,
}

impl TrustGuard {
    fn admits(&self, path: &Path) -> bool {
        let overlaps = |other: &PathBuf| path.starts_with(other) || other.starts_with(path);
        !self.protected.iter().any(overlaps) && !self.writable.iter().any(overlaps)
    }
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

/// A variable name a paid route would need: an app credential, or anything that reads like a
/// key, token or secret.
fn credential_like(name: &str) -> bool {
    if crate::domain::services::app_credentials::is_app_credential_name(name) {
        return true;
    }
    let upper = name.to_ascii_uppercase();
    [
        "KEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "CREDENTIAL",
        "AUTH",
        "COOKIE",
    ]
    .iter()
    .any(|word| upper.contains(word))
}

/// Read and validate the registration `name` of `path`. Every call re-reads the file;
/// nothing is cached.
pub fn load_profile(
    path: &Path,
    guard: &TrustGuard,
    name: &str,
) -> Result<AgentProfile, ProfileError> {
    let text = read_trusted_file(path, guard)?;
    let file: RegistryFile = toml::from_str(&text).map_err(|_| ProfileError::Invalid)?;
    if file.agent.is_empty() || file.agent.len() > MAX_AGENTS {
        return Err(ProfileError::Invalid);
    }
    let mut names = BTreeSet::new();
    for entry in &file.agent {
        if !valid_token(&entry.name, &['_', '-', '.']) || !names.insert(entry.name.as_str()) {
            return Err(ProfileError::Invalid);
        }
    }
    let entry = file
        .agent
        .iter()
        .find(|entry| entry.name == name)
        .ok_or(ProfileError::Unknown)?;
    validate_entry(entry, guard)
}

fn read_trusted_file(path: &Path, guard: &TrustGuard) -> Result<String, ProfileError> {
    let canonical = std::fs::canonicalize(path).map_err(|_| ProfileError::Unknown)?;
    if canonical.starts_with(&guard.workspace)
        || guard
            .writable
            .iter()
            .any(|root| canonical.starts_with(root))
    {
        return Err(ProfileError::Untrusted);
    }
    let (parent, leaf) = walk_to_parent(&canonical)?;
    let parent_meta = std::fs::File::from(
        open_at(
            parent.as_raw_fd(),
            c".",
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        )
        .map_err(|_| ProfileError::Untrusted)?,
    )
    .metadata()
    .map_err(|_| ProfileError::Untrusted)?;
    if !owner_ok(&parent_meta, true) {
        return Err(ProfileError::Untrusted);
    }
    // Non-blocking, so a FIFO planted at the path cannot stall the call before the
    // regular-file check below.
    let mut file = std::fs::File::from(
        open_at(
            parent.as_raw_fd(),
            &leaf,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
        .map_err(|_| ProfileError::Untrusted)?,
    );
    let meta = file.metadata().map_err(|_| ProfileError::Untrusted)?;
    if !meta.is_file() || !owner_ok(&meta, false) || meta.len() > MAX_REGISTRY_BYTES {
        return Err(ProfileError::Untrusted);
    }
    let mut text = String::new();
    (&mut file)
        .take(MAX_REGISTRY_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| ProfileError::Invalid)?;
    if text.len() as u64 > MAX_REGISTRY_BYTES {
        return Err(ProfileError::Invalid);
    }
    Ok(text)
}

fn validate_object(
    path: &Path,
    guard: &TrustGuard,
    want_executable: bool,
) -> Result<TrustedObject, ProfileError> {
    if !path.is_absolute() {
        return Err(ProfileError::Invalid);
    }
    let canonical = std::fs::canonicalize(path).map_err(|_| ProfileError::Invalid)?;
    let (object, meta) = open_trusted_object(&canonical)?;
    if want_executable && (!meta.is_file() || meta.mode() & 0o111 == 0) {
        return Err(ProfileError::Invalid);
    }
    if !owner_ok(&meta, true) || !guard.admits(&canonical) {
        return Err(ProfileError::Untrusted);
    }
    Ok(object)
}

fn validate_entry(entry: &AgentEntry, guard: &TrustGuard) -> Result<AgentProfile, ProfileError> {
    if entry.args.len() > MAX_ARGS
        || entry.args.iter().any(|arg| !valid_text(arg))
        || entry.read_paths.len() > MAX_READ_PATHS
        || entry.env.len() > MAX_ENV
    {
        return Err(ProfileError::Invalid);
    }
    for (key, value) in &entry.env {
        if !valid_token(key, &['_']) || !valid_text(value) {
            return Err(ProfileError::Invalid);
        }
        if credential_like(key) {
            return Err(ProfileError::PaidRoute);
        }
    }
    let secs = |value: Option<u64>, default: Duration, max: Duration| match value {
        None => Ok(default),
        Some(0) => Err(ProfileError::Invalid),
        Some(secs) => Ok(Duration::from_secs(secs).min(max)),
    };
    let deadline = secs(entry.max_runtime_secs, DEFAULT_RUNTIME, MAX_RUNTIME)?;
    let teardown = secs(entry.teardown_secs, DEFAULT_TEARDOWN, MAX_TEARDOWN)?;
    let mut command = validate_object(&entry.command, guard, true)?;
    command.digest = Some(executable_digest(&command)?);
    let mut read_paths = Vec::with_capacity(entry.read_paths.len());
    for path in &entry.read_paths {
        read_paths.push(validate_object(path, guard, false)?);
    }
    Ok(AgentProfile {
        name: entry.name.clone(),
        command,
        args: entry.args.clone(),
        read_paths,
        env: entry
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        grants: Grants {
            fs_read: entry.fs_read,
            fs_write: entry.fs_write,
            terminal: entry.terminal,
        },
        deadline,
        teardown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    struct Fixture {
        _dir: tempfile::TempDir,
        base: PathBuf,
        guard: TrustGuard,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(dir.path()).unwrap();
            let workspace = base.join("ws");
            std::fs::create_dir(&workspace).unwrap();
            let guard = TrustGuard {
                workspace: workspace.clone(),
                protected: vec![workspace],
                writable: Vec::new(),
            };
            Self {
                _dir: dir,
                base,
                guard,
            }
        }

        fn write(&self, name: &str, body: &str, mode: u32) -> PathBuf {
            let path = self.base.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        }

        fn registry(&self, body: &str) -> PathBuf {
            self.write(REGISTRY_FILE, body, 0o600)
        }
    }

    fn entry(command: &Path, extra: &str) -> String {
        format!(
            "[[agent]]\nname = \"peer\"\ncommand = \"{}\"\n{extra}\n",
            command.display()
        )
    }

    #[test]
    fn a_trusted_entry_loads_with_independent_default_off_grants() {
        let f = Fixture::new();
        let exe = f.write("peer", "#!/bin/sh\n", 0o700);
        let file = f.registry(&entry(&exe, "env = { MARKER = \"seen\" }\nfs_read = true"));
        let profile = load_profile(&file, &f.guard, "peer").unwrap();
        assert_eq!(
            profile.grants,
            Grants {
                fs_read: true,
                fs_write: false,
                terminal: false
            }
        );
        assert_eq!(profile.env, vec![("MARKER".to_owned(), "seen".to_owned())]);
        assert!(profile.command.digest.is_some());
        assert_eq!(profile.deadline, DEFAULT_RUNTIME);
    }

    #[test]
    fn no_entry_means_no_agent_and_a_collision_rejects_the_whole_file() {
        let f = Fixture::new();
        let exe = f.write("peer", "#!/bin/sh\n", 0o700);
        let file = f.registry(&entry(&exe, ""));
        assert_eq!(
            load_profile(&file, &f.guard, "other"),
            Err(ProfileError::Unknown)
        );
        let twice = format!("{0}{0}", entry(&exe, ""));
        let file = f.registry(&twice);
        assert_eq!(
            load_profile(&file, &f.guard, "peer"),
            Err(ProfileError::Invalid)
        );
        assert_eq!(
            load_profile(&f.base.join("missing.toml"), &f.guard, "peer"),
            Err(ProfileError::Unknown)
        );
    }

    #[test]
    fn a_credential_looking_variable_or_a_writable_file_is_refused() {
        let f = Fixture::new();
        let exe = f.write("peer", "#!/bin/sh\n", 0o700);
        for name in ["OPENAI_API_KEY", "MY_TOKEN", "ANTHROPIC_API_KEY"] {
            let file = f.registry(&entry(&exe, &format!("env = {{ {name} = \"x\" }}")));
            assert_eq!(
                load_profile(&file, &f.guard, "peer"),
                Err(ProfileError::PaidRoute),
                "{name}"
            );
        }
        let loose = f.write(REGISTRY_FILE, &entry(&exe, ""), 0o666);
        assert_eq!(
            load_profile(&loose, &f.guard, "peer"),
            Err(ProfileError::Untrusted)
        );
        let loose_exe = f.write("loose", "#!/bin/sh\n", 0o777);
        let file = f.registry(&entry(&loose_exe, ""));
        assert_eq!(
            load_profile(&file, &f.guard, "peer"),
            Err(ProfileError::Untrusted)
        );
    }

    #[test]
    fn a_registration_inside_the_workspace_is_never_trusted() {
        let f = Fixture::new();
        let exe = f.write("peer", "#!/bin/sh\n", 0o700);
        let inside = f.guard.workspace.join(REGISTRY_FILE);
        std::fs::write(&inside, entry(&exe, "")).unwrap();
        std::fs::set_permissions(&inside, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            load_profile(&inside, &f.guard, "peer"),
            Err(ProfileError::Untrusted)
        );
    }
}
