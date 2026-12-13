//! The validated operator registration (Story 23.2a, AC1, AC6).
//!
//! `hooks.toml` holds at most one check per phase: an absolute executable and a
//! fixed, literal argument vector. There is no shell, no PATH search, no
//! interpolation, no environment and no working directory in it, and no key from
//! the model, the workspace or a peer can reach it. The executable and every read
//! grant are validated as *objects* (see [`crate::adapters::trusted_fs`]) and the
//! executable's content digest is pinned, then re-verified immediately before exec.
//!
//! ```toml
//! [on_stop]
//! command = "/usr/local/bin/rustain"
//! args = ["__hook-driver", "price-jq", "/usr/bin/jq"]
//! read_paths = ["/usr/lib"]
//! result_protocol = "driver-v1"
//! ```

use std::io::Read as _;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::adapters::trusted_fs::{
    TrustedObject, executable_digest, open_at, open_trusted_object, owner_ok, walk_to_parent,
};
use crate::domain::models::hooks::HookPhase;

const MAX_ARGS: usize = 32;
const MAX_READ_PATHS: usize = 64;
const MAX_FIELD_BYTES: usize = 4096;

/// First argument of the trusted golden-test driver invocation.
pub const DRIVER_ARG0: &str = "__hook-driver";
/// The one reviewed driver test: the workspace's `price.jq` transform.
pub const DRIVER_TEST_PRICE_JQ: &str = "price-jq";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HooksFile {
    before_tool: Option<Entry>,
    after_tool: Option<Entry>,
    on_stop: Option<Entry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    command: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    read_paths: Vec<PathBuf>,
    #[serde(default)]
    result_protocol: Option<String>,
}

/// How the check's verdict is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultProtocol {
    /// Normal zero exit is success; any other status is an unclassified failure.
    Generic,
    /// The trusted golden-test driver reports `P` / `F` on a private pipe (fd 3).
    DriverV1,
}

/// One validated check.
#[derive(Clone, PartialEq, Eq)]
pub struct HookRegistration {
    pub(crate) phase: HookPhase,
    pub(crate) command: TrustedObject,
    pub(crate) args: Vec<String>,
    /// Operator runtime grants, then (for the driver) the invocation's own inputs.
    pub(crate) read_paths: Vec<TrustedObject>,
    pub(crate) protocol: ResultProtocol,
}

/// The program and arguments are operator configuration; keep them out of `Debug`.
impl std::fmt::Debug for HookRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HookRegistration")
            .field("phase", &self.phase)
            .field("protocol", &self.protocol)
            .finish_non_exhaustive()
    }
}

/// The checks registered by the operator.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookRegistry {
    before_tool: Option<HookRegistration>,
    after_tool: Option<HookRegistration>,
    on_stop: Option<HookRegistration>,
}

impl HookRegistry {
    pub fn get(&self, phase: HookPhase) -> Option<&HookRegistration> {
        match phase {
            HookPhase::BeforeTool => self.before_tool.as_ref(),
            HookPhase::AfterTool => self.after_tool.as_ref(),
            HookPhase::OnStop => self.on_stop.as_ref(),
        }
    }

    pub fn is_empty(&self) -> bool {
        HookPhase::ALL
            .iter()
            .all(|phase| self.get(*phase).is_none())
    }
}

/// Paths a registration may not name, from trusted host state.
#[derive(Clone, Debug, Default)]
pub struct TrustGuard {
    /// The designated workspace (canonical): no executable or grant may live in it,
    /// since workspace code could replace it.
    pub workspace: PathBuf,
    /// rustain's configuration (platform, effective and explicitly loaded files), data
    /// and credential locations (canonical or lexical). No executable or read grant may
    /// overlap them, by path or by object identity.
    pub protected: Vec<PathBuf>,
    /// The roots the session's tool commands can write (canonical). No executable, grant or
    /// dependency may be exposed through any of them: a tool could replace it.
    pub writable: Vec<PathBuf>,
}

impl TrustGuard {
    fn admits(&self, path: &Path) -> bool {
        let overlaps = |other: &PathBuf| {
            path.starts_with(other)
                || other.starts_with(path)
                || crate::infrastructure::sandbox::shares_object(other, path)
        };
        !path.starts_with(&self.workspace)
            && !self.protected.iter().any(overlaps)
            && !self.writable.iter().any(overlaps)
    }
}

/// Why the registration was refused; always names the phase and field, never a secret.
#[derive(Debug, PartialEq, Eq)]
pub struct RegistryError(pub String);

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "hook registration is invalid: {}", self.0)
    }
}

impl std::error::Error for RegistryError {}

fn bad(phase: HookPhase, why: impl std::fmt::Display) -> RegistryError {
    RegistryError(format!("[{}] {why}", phase.name()))
}

fn valid_text(text: &str) -> bool {
    text.len() <= MAX_FIELD_BYTES && !text.contains('\0')
}

impl HookRegistry {
    /// Parse and validate `text`. Every entry is validated before any is used; one bad
    /// entry rejects the whole file, so no partial registration can arm.
    pub fn parse(text: &str, guard: &TrustGuard) -> Result<Self, RegistryError> {
        let file: HooksFile = toml::from_str(text).map_err(|error| {
            let mut message = error.message().to_owned();
            message.truncate(200);
            RegistryError(format!("malformed hooks.toml: {message}"))
        })?;
        let build = |phase: HookPhase, entry: Option<Entry>| {
            entry
                .map(|entry| validate_entry(phase, entry, guard))
                .transpose()
        };
        Ok(Self {
            before_tool: build(HookPhase::BeforeTool, file.before_tool)?,
            after_tool: build(HookPhase::AfterTool, file.after_tool)?,
            on_stop: build(HookPhase::OnStop, file.on_stop)?,
        })
    }
}

fn validate_object(
    phase: HookPhase,
    what: &str,
    path: &Path,
    guard: &TrustGuard,
    executable: bool,
) -> Result<(TrustedObject, std::fs::Metadata), RegistryError> {
    if !path.is_absolute() {
        return Err(bad(phase, format_args!("{what} must be an absolute path")));
    }
    let canonical = std::fs::canonicalize(path).map_err(|_| {
        bad(
            phase,
            format_args!("{what} {} does not exist", path.display()),
        )
    })?;
    let (object, meta) = open_trusted_object(&canonical).map_err(|_| {
        bad(
            phase,
            format_args!(
                "{what} {} is not trusted: every directory above it must be owned by you or \
                 root and not writable by group or others",
                canonical.display()
            ),
        )
    })?;
    if executable && (!meta.is_file() || std::os::unix::fs::MetadataExt::mode(&meta) & 0o111 == 0) {
        return Err(bad(
            phase,
            format_args!("{what} {} is not an executable file", canonical.display()),
        ));
    }
    if !owner_ok(&meta, true) {
        return Err(bad(
            phase,
            format_args!(
                "{what} {} is not owned by you or root, or is writable by group or others",
                canonical.display()
            ),
        ));
    }
    if !guard.admits(&canonical) {
        return Err(bad(
            phase,
            format_args!(
                "{what} {} lies in the workspace or overlaps rustain's configuration or \
                 credential locations",
                canonical.display()
            ),
        ));
    }
    Ok((object, meta))
}

/// The first bytes of the executable, read through the object walk.
fn head_of(object: &TrustedObject) -> Option<Vec<u8>> {
    let (parent, leaf) = walk_to_parent(&object.path).ok()?;
    let file = std::fs::File::from(
        open_at(
            parent.as_raw_fd(),
            &leaf,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
        .ok()?,
    );
    let mut head = Vec::new();
    file.take(256).read_to_end(&mut head).ok()?;
    Some(head)
}

/// Reject, at registration, executable forms the confined exec cannot run, rather than
/// accept them and skip silently at launch.
fn check_executable_form(
    phase: HookPhase,
    command: &TrustedObject,
    grants: &[TrustedObject],
) -> Result<(), RegistryError> {
    let head = head_of(command)
        .ok_or_else(|| bad(phase, "the executable could not be read for validation"))?;
    if head.starts_with(b"\x7fELF") {
        return Ok(());
    }
    if let Some(line) = head.strip_prefix(b"#!") {
        let line = line.split(|b| *b == b'\n').next().unwrap_or_default();
        let interpreter = line
            .split(|b| *b == b' ' || *b == b'\t')
            .find(|part| !part.is_empty())
            .and_then(|part| std::str::from_utf8(part).ok())
            .map(PathBuf::from);
        let granted = interpreter.as_ref().is_some_and(|interpreter| {
            interpreter.is_absolute()
                && std::fs::canonicalize(interpreter).is_ok_and(|canonical| {
                    grants
                        .iter()
                        .any(|grant| canonical.starts_with(&grant.path))
                })
        });
        return if granted {
            Ok(())
        } else {
            Err(bad(
                phase,
                "unsupported executable form: a script whose interpreter is not covered by \
                 `read_paths`; register the native interpreter as the command (for example \
                 /usr/bin/sh with args [\"-c\", \"...\"]) or add the interpreter to `read_paths`",
            ))
        };
    }
    Err(bad(
        phase,
        "unsupported executable form: it is neither a native executable nor a script with a \
         `#!` line",
    ))
}

fn validate_entry(
    phase: HookPhase,
    entry: Entry,
    guard: &TrustGuard,
) -> Result<HookRegistration, RegistryError> {
    if entry.args.len() > MAX_ARGS || entry.args.iter().any(|arg| !valid_text(arg)) {
        return Err(bad(
            phase,
            format_args!("`args` takes at most {MAX_ARGS} literal strings of at most 4096 bytes"),
        ));
    }
    if entry.read_paths.len() > MAX_READ_PATHS {
        return Err(bad(
            phase,
            format_args!("`read_paths` takes at most {MAX_READ_PATHS} entries"),
        ));
    }
    let protocol = match entry.result_protocol.as_deref() {
        None => ResultProtocol::Generic,
        Some("driver-v1") => ResultProtocol::DriverV1,
        Some(_) => {
            return Err(bad(
                phase,
                "unknown `result_protocol` (the only supported mode is \"driver-v1\")",
            ));
        }
    };
    let (mut command, _) = validate_object(phase, "`command`", &entry.command, guard, true)?;
    command.digest = Some(
        executable_digest(&command)
            .map_err(|_| bad(phase, "the executable could not be read for validation"))?,
    );
    let mut read_paths = Vec::with_capacity(entry.read_paths.len() + 1);
    for path in &entry.read_paths {
        read_paths.push(validate_object(phase, "`read_paths` entry", path, guard, false)?.0);
    }
    if protocol == ResultProtocol::DriverV1 {
        let driver_input = validate_driver(phase, &command, &entry.args, guard)?;
        read_paths.push(driver_input);
    }
    check_executable_form(phase, &command, &read_paths)?;
    Ok(HookRegistration {
        phase,
        command,
        args: entry.args,
        read_paths,
        protocol,
    })
}

/// `result_protocol = "driver-v1"` is bound to this very rustain executable running
/// the reviewed `price-jq` invocation, never to an arbitrary interpreter, wrapper or
/// project entry point. The one input the driver needs, the fixed `jq`, is returned as
/// a read grant of the invocation itself.
fn validate_driver(
    phase: HookPhase,
    command: &TrustedObject,
    args: &[String],
    guard: &TrustGuard,
) -> Result<TrustedObject, RegistryError> {
    use std::os::unix::fs::MetadataExt as _;
    let own = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .and_then(std::fs::metadata)
        .map_err(|_| bad(phase, "this rustain executable could not be identified"))?;
    if own.dev() != command.dev || own.ino() != command.ino {
        return Err(bad(
            phase,
            "`result_protocol = \"driver-v1\"` is only supported for this rustain executable \
             as `command` (the trusted golden-test driver); it is not available for an \
             interpreter, wrapper or other program",
        ));
    }
    let shape_ok = args.len() == 3 && args[0] == DRIVER_ARG0 && args[1] == DRIVER_TEST_PRICE_JQ;
    if !shape_ok {
        return Err(bad(
            phase,
            format_args!(
                "`result_protocol = \"driver-v1\"` requires `args = [\"{DRIVER_ARG0}\", \
                 \"{DRIVER_TEST_PRICE_JQ}\", \"<absolute path of jq>\"]`"
            ),
        ));
    }
    let (jq, _) = validate_object(phase, "the driver's jq", Path::new(&args[2]), guard, true)?;
    // The driver is given the canonical path; a spelling that resolves elsewhere is refused.
    if jq.path != Path::new(&args[2]) {
        return Err(bad(
            phase,
            format_args!(
                "the driver's jq must be given by its real path ({})",
                jq.path.display()
            ),
        ));
    }
    Ok(jq)
}
