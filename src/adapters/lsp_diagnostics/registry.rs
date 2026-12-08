//! The trusted per-user language-server registration (Story 23.12, AC3).
//!
//! Only this operator-owned file can name a program. It lives in the user's
//! configuration directory, never in the workspace, and is validated at every
//! call before any entry is read: a regular file the user owns, not writable by
//! group or others, outside every path the tools can write or read as workspace
//! state. The registered executable and every read grant are held to the same
//! rules, and they are validated as *objects*: the canonical path is walked
//! directory by directory with descriptors, every ancestor must be owned by the
//! user or root and not writable by others (a root-owned sticky directory such as
//! `/tmp` qualifies, since only an entry's owner can replace it), and the object's
//! device and inode are recorded so the sandbox can grant exactly that object.
//! A collision between two entries rejects the whole file, so a later entry can
//! never shadow an earlier one. There is no PATH search, no default server and no
//! discovery: an absent entry means no server. The server's environment is empty
//! (no key in the file can add to it) so a credential-looking value can never be
//! forwarded; the fixed `args` are the only configuration.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

/// The registration file's name inside the user's configuration directory.
pub const REGISTRY_FILE: &str = "lsp-servers.toml";

const MAX_REGISTRY_BYTES: u64 = 64 * 1024;
const MAX_SERVERS: usize = 16;
const MAX_ARGS: usize = 32;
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
    read_paths: Vec<PathBuf>,
    /// A typed, fixed project setup (never free-form JSON): the client builds the server's
    /// options from its own template.
    #[serde(default)]
    initialization: Option<Initialization>,
    /// The Rust sysroot a `rust-project` setup links; validated like an executable's grant.
    #[serde(default)]
    sysroot: Option<PathBuf>,
}

/// The fixed project setups a registration can ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Initialization {
    /// rust-analyzer: the document is written into the server's private directory as the root
    /// module of a single linked crate (sysroot from `sysroot`, build scripts and proc macros
    /// off, no check-on-save); the server must prove it loaded the project before it is asked.
    RustProject,
}

/// A validated object: its canonical path and the identity found there.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct TrustedObject {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    /// SHA-256 of an executable's content at validation, re-verified immediately before
    /// exec (the program is exec'd by path, so identity and content are pinned instead).
    pub digest: Option<[u8; 32]>,
}

/// One validated registration.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Registration {
    pub language_id: String,
    pub command: TrustedObject,
    pub args: Vec<String>,
    pub read_paths: Vec<TrustedObject>,
    pub initialization: Option<Initialization>,
    /// Present exactly when `initialization` is `RustProject`; also a read grant.
    pub sysroot: Option<TrustedObject>,
    /// rust-analyzer (by the configured or resolved program name) registered without a
    /// project setup: it answers "no diagnostics" for a document that belongs to no project,
    /// so a clean result could never be established and the check is refused.
    pub needs_project_setup: bool,
}

/// The program and arguments are operator configuration; keep them out of any
/// `Debug` output.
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

/// A directory nobody else can swap an entry in: owned by the user or root and not
/// writable by others, or a root-owned sticky directory (`/tmp`), where only an entry's
/// owner may rename or remove it.
fn trusted_directory(meta: &std::fs::Metadata) -> bool {
    owner_ok(meta, true) || (meta.uid() == 0 && meta.mode() & 0o1000 != 0)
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

fn open_at(parent: i32, name: &std::ffi::CStr, flags: i32) -> std::io::Result<OwnedFd> {
    // SAFETY: `name` is NUL-terminated and `parent` is a descriptor this function's
    // caller owns for the duration of the call.
    let fd = unsafe { libc::openat(parent, name.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by `openat` and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Walk the canonical path from `/` with descriptors, refusing a symlink anywhere and
/// any ancestor another user could replace an entry in. Returns the descriptor of the
/// final object's parent directory and the object's name: every later open is relative
/// to that descriptor, so nothing is looked up by pathname after the checks.
fn walk_to_parent(canonical: &Path) -> Result<(OwnedFd, std::ffi::CString), RegistryError> {
    let untrusted = |_| RegistryError::Untrusted;
    let mut current = open_at(
        libc::AT_FDCWD,
        c"/",
        libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW,
    )
    .map_err(untrusted)?;
    let mut names = Vec::new();
    for component in canonical.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => names.push(name),
            _ => return Err(RegistryError::Untrusted),
        }
    }
    let (leaf, ancestors) = names.split_last().ok_or(RegistryError::Untrusted)?;
    for name in ancestors {
        let c_name =
            std::ffi::CString::new(name.as_bytes()).map_err(|_| RegistryError::Untrusted)?;
        let next = open_at(
            current.as_raw_fd(),
            &c_name,
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_DIRECTORY,
        )
        .map_err(untrusted)?;
        let meta = std::fs::File::from(next.try_clone().map_err(untrusted)?)
            .metadata()
            .map_err(untrusted)?;
        if !trusted_directory(&meta) {
            return Err(RegistryError::Untrusted);
        }
        current = next;
    }
    let leaf = std::ffi::CString::new(leaf.as_bytes()).map_err(|_| RegistryError::Untrusted)?;
    Ok((current, leaf))
}

/// Identity and metadata of the object at `canonical`, taken from the descriptor opened
/// through [`walk_to_parent`], not from a second lookup.
fn open_trusted_object(
    canonical: &Path,
) -> Result<(TrustedObject, std::fs::Metadata), RegistryError> {
    let untrusted = |_| RegistryError::Untrusted;
    let (parent, leaf) = walk_to_parent(canonical)?;
    let object =
        open_at(parent.as_raw_fd(), &leaf, libc::O_PATH | libc::O_NOFOLLOW).map_err(untrusted)?;
    let meta = std::fs::File::from(object).metadata().map_err(untrusted)?;
    if meta.file_type().is_symlink() {
        return Err(RegistryError::Untrusted);
    }
    let object = TrustedObject {
        path: canonical.to_path_buf(),
        dev: meta.dev(),
        ino: meta.ino(),
        digest: None,
    };
    Ok((object, meta))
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
    // Every directory above the file is checked through descriptors, and the file is opened
    // relative to its parent descriptor and checked through its own descriptor: the object
    // that is validated is the object that is read, with no pathname reopen in between.
    let (parent, leaf) = walk_to_parent(&canonical)?;
    let parent_meta = std::fs::File::from(
        open_at(
            parent.as_raw_fd(),
            c".",
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        )
        .map_err(|_| RegistryError::Untrusted)?,
    )
    .metadata()
    .map_err(|_| RegistryError::Untrusted)?;
    if !owner_ok(&parent_meta, true) {
        return Err(RegistryError::Untrusted);
    }
    // Non-blocking, so a FIFO planted at the path cannot stall the call before the
    // regular-file check below.
    let mut file = std::fs::File::from(
        open_at(
            parent.as_raw_fd(),
            &leaf,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
        .map_err(|_| RegistryError::Untrusted)?,
    );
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

fn validate_object(
    path: &Path,
    guard: &TrustGuard,
    want_executable: bool,
) -> Result<TrustedObject, RegistryError> {
    if !path.is_absolute() {
        return Err(RegistryError::Invalid);
    }
    let canonical = std::fs::canonicalize(path).map_err(|_| RegistryError::Invalid)?;
    let (object, meta) = open_trusted_object(&canonical)?;
    if want_executable && (!meta.is_file() || meta.mode() & 0o111 == 0) {
        return Err(RegistryError::Invalid);
    }
    if !owner_ok(&meta, true) || !guard.admits(&canonical) {
        return Err(RegistryError::Untrusted);
    }
    Ok(object)
}

fn validate_entry(entry: &ServerEntry, guard: &TrustGuard) -> Result<Registration, RegistryError> {
    if !valid_token(&entry.language_id, &['_', '+', '-', '.'])
        || entry.extensions.is_empty()
        || entry.args.len() > MAX_ARGS
        || entry.args.iter().any(|arg| !valid_text(arg))
        || entry.read_paths.len() > MAX_READ_PATHS
    {
        return Err(RegistryError::Invalid);
    }
    let mut command = validate_object(&entry.command, guard, true)?;
    command.digest = Some(executable_digest(&command)?);
    let names_rust_analyzer = |path: &Path| {
        path.file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| name.to_ascii_lowercase().contains("rust-analyzer"))
    };
    let needs_project_setup = entry.initialization.is_none()
        && (names_rust_analyzer(&entry.command) || names_rust_analyzer(&command.path));
    let mut read_paths = Vec::with_capacity(entry.read_paths.len());
    for path in &entry.read_paths {
        read_paths.push(validate_object(path, guard, false)?);
    }
    // A rust-project setup needs a Rust file type and a sysroot; a sysroot alone means nothing.
    let sysroot = match (entry.initialization, &entry.sysroot) {
        (Some(Initialization::RustProject), Some(path)) => {
            if entry
                .extensions
                .iter()
                .any(|e| !e.eq_ignore_ascii_case("rs"))
            {
                return Err(RegistryError::Invalid);
            }
            let object = validate_object(path, guard, false)?;
            if !std::fs::metadata(&object.path).is_ok_and(|meta| meta.is_dir()) {
                return Err(RegistryError::Invalid);
            }
            Some(object)
        }
        (None, None) => None,
        _ => return Err(RegistryError::Invalid),
    };
    Ok(Registration {
        language_id: entry.language_id.clone(),
        command,
        args: entry.args.clone(),
        read_paths,
        initialization: entry.initialization,
        sysroot,
        needs_project_setup,
    })
}

/// SHA-256 of the executable, read through the parent-descriptor walk and checked against the
/// recorded device and inode. Used at validation and again immediately before exec.
pub(super) fn executable_digest(object: &TrustedObject) -> Result<[u8; 32], RegistryError> {
    use sha2::{Digest as _, Sha256};
    let (parent, leaf) = walk_to_parent(&object.path)?;
    let mut file = std::fs::File::from(
        open_at(
            parent.as_raw_fd(),
            &leaf,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
        .map_err(|_| RegistryError::Untrusted)?,
    );
    let meta = file.metadata().map_err(|_| RegistryError::Untrusted)?;
    if !meta.is_file() || meta.dev() != object.dev || meta.ino() != object.ino {
        return Err(RegistryError::Untrusted);
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|_| RegistryError::Untrusted)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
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

    #[test]
    fn an_environment_key_is_not_part_of_a_registration() {
        let f = fixture();
        let path = write(
            &f.config,
            REGISTRY_FILE,
            &entry(&f.program, "env = { API_KEY = \"sk-secret\" }"),
            0o600,
        );
        assert_eq!(
            Registry::load(&path, &f.guard).unwrap_err(),
            RegistryError::Invalid,
            "no value can be forwarded into the server's environment"
        );
    }

    #[test]
    fn a_program_beneath_a_directory_others_can_write_is_untrusted() {
        let f = fixture();
        let bin = f.program.parent().unwrap();
        std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o777)).unwrap();
        let path = write(&f.config, REGISTRY_FILE, &entry(&f.program, ""), 0o600);
        assert_eq!(
            Registry::load(&path, &f.guard).unwrap_err(),
            RegistryError::Untrusted,
            "an intermediate directory another user can modify can redirect the path"
        );
    }

    #[test]
    fn validation_records_the_identity_of_the_object_it_opened() {
        use std::os::unix::fs::MetadataExt as _;
        let f = fixture();
        let path = write(&f.config, REGISTRY_FILE, &entry(&f.program, ""), 0o600);
        let registry = Registry::load(&path, &f.guard).unwrap();
        let found = registry.for_extension("rs").unwrap();
        let meta = std::fs::metadata(&f.program).unwrap();
        assert_eq!(
            (found.command.dev, found.command.ino),
            (meta.dev(), meta.ino())
        );
    }

    #[test]
    fn a_rust_project_setup_needs_a_trusted_sysroot_directory_and_a_rust_extension() {
        let f = fixture();
        let sysroot = f.program.parent().unwrap().join("sysroot");
        std::fs::create_dir(&sysroot).unwrap();
        std::fs::set_permissions(&sysroot, std::fs::Permissions::from_mode(0o700)).unwrap();
        let good = format!(
            "initialization = \"rust-project\"\nsysroot = \"{}\"",
            sysroot.display()
        );
        let path = write(&f.config, REGISTRY_FILE, &entry(&f.program, &good), 0o600);
        let registry = Registry::load(&path, &f.guard).expect("a typed project setup");
        let found = registry.for_extension("rs").unwrap();
        assert_eq!(found.initialization, Some(Initialization::RustProject));
        assert_eq!(found.sysroot.as_ref().unwrap().path, sysroot);

        let file_sysroot = f.program.display().to_string();
        for (name, extra) in [
            ("no sysroot", "initialization = \"rust-project\"".to_owned()),
            (
                "sysroot without a setup",
                format!("sysroot = \"{}\"", sysroot.display()),
            ),
            (
                "a file is not a sysroot",
                format!("initialization = \"rust-project\"\nsysroot = \"{file_sysroot}\""),
            ),
            (
                "an unknown kind",
                format!(
                    "initialization = \"cargo\"\nsysroot = \"{}\"",
                    sysroot.display()
                ),
            ),
            (
                "free-form options",
                format!("{good}\ninitialization_options = {{ a = 1 }}"),
            ),
        ] {
            let path = write(&f.config, REGISTRY_FILE, &entry(&f.program, &extra), 0o600);
            assert_eq!(
                Registry::load(&path, &f.guard).unwrap_err(),
                RegistryError::Invalid,
                "{name}"
            );
        }
        let python = "[[server]]\nlanguage_id = \"py\"\nextensions = [\"py\"]\ncommand = \"{}\"\n"
            .to_owned()
            + &good;
        let python = python.replacen("{}", &f.program.display().to_string(), 1);
        let path = write(&f.config, REGISTRY_FILE, &python, 0o600);
        assert_eq!(
            Registry::load(&path, &f.guard).unwrap_err(),
            RegistryError::Invalid,
            "the rust-project setup is for Rust files only"
        );
    }
}
