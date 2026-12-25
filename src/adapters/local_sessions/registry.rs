//! The per-account live-session registry and one daemon's presence in it.
//!
//! Layout (all private to the effective UID):
//!
//! ```text
//! <root>/                      0700, the verified registry
//!   .registry.lock             0600, serializes publish and reap
//!   s-<32 hex>/                0700, one incarnation, random and exclusive
//!     lock                     0600, held (flock) for the incarnation's life
//!     token                    0600, the private signing seed; never sent
//!     mesh.sock                0600, the dedicated listener
//!     registration.json        0600, bounded descriptor, published LAST
//! ```
//!
//! The registration descriptor (format 2) holds no path: only the selector, the
//! pinned public key, the daemon PID the client compares with the socket's kernel
//! credentials and the session's stable scope principal, which only a receiver
//! reads and no listing shows. It is renamed into place only after the listener
//! can answer.

use std::ffi::OsString;
use std::fs::{DirBuilder, File, Permissions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use tokio::net::UnixListener;

use super::fsx::{self, DirPolicy, Refusal};
use super::{MAX_CANDIDATES, MAX_REGISTRATION_BYTES};
use crate::domain::models::conversation_delivery::{
    LocalPrincipal, SESSION_PRINCIPAL_PREFIX, SessionIncarnation,
};

/// The registration format this build writes and reads. Format 1 carried no
/// scope; a reader skips it as unrecognized.
pub const REGISTRATION_FORMAT: u32 = 2;

const REGISTRY_LOCK: &str = ".registry.lock";
/// What an incarnation directory's name begins with, before the selector.
pub const INCARNATION_PREFIX: &str = "s-";
const LOCK_FILE: &str = "lock";
const TOKEN_FILE: &str = "token";
const SOCKET_FILE: &str = "mesh.sock";
const REGISTRATION_FILE: &str = "registration.json";
const REGISTRATION_TMP: &str = "registration.tmp";

/// A fresh identity for one process start: the opaque selector and the signing
/// key. Nothing here touches the filesystem; the key is private until
/// [`Publication::create`] stores its seed.
pub struct Incarnation {
    id: [u8; 16],
    seed: [u8; 32],
    key: SigningKey,
}

impl Default for Incarnation {
    fn default() -> Self {
        Self::new()
    }
}

impl Incarnation {
    pub fn new() -> Self {
        let mut id = [0u8; 16];
        let mut seed = [0u8; 32];
        OsRng.fill_bytes(&mut id);
        OsRng.fill_bytes(&mut seed);
        Self {
            id,
            seed,
            key: SigningKey::from_bytes(&seed),
        }
    }

    /// A fresh signing key under the identity of `session`, so that the selector
    /// is the 16 bytes of the receiver's incarnation in hex.
    pub fn for_session(session: SessionIncarnation) -> Self {
        let mut seed = [0u8; 32];
        OsRng.fill_bytes(&mut seed);
        Self {
            id: session.as_bytes(),
            seed,
            key: SigningKey::from_bytes(&seed),
        }
    }

    /// The same identity as the receiver's incarnation type.
    pub fn session(&self) -> SessionIncarnation {
        SessionIncarnation::from_bytes(self.id)
    }

    /// The opaque, non-secret selector: 32 lowercase hex characters. A restart
    /// or a conversation replacement is a new incarnation and a new selector.
    pub fn selector(&self) -> String {
        hex::encode(self.id)
    }

    pub fn public_key(&self) -> VerifyingKey {
        self.key.verifying_key()
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.key.sign(message).to_bytes()
    }

    fn directory_name(&self) -> String {
        format!("{INCARNATION_PREFIX}{}", self.selector())
    }
}

/// The bounded registration descriptor.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub v: u32,
    pub selector: String,
    /// Ed25519 public key, lowercase hex.
    pub public_key: String,
    /// The daemon process the socket's kernel credentials must name.
    pub pid: u32,
    /// The session's stable scope principal, `session-<32 hex>`. Never listed.
    pub scope: String,
}

/// `text` as a session scope principal: `session-` and 32 lowercase hex digits.
fn scope_principal(text: &str) -> Option<LocalPrincipal> {
    let digits = text.strip_prefix(SESSION_PRINCIPAL_PREFIX)?;
    super::wire::decode_hex::<16>(digits)?;
    LocalPrincipal::parse(text).ok()
}

/// One registered incarnation, opened and verified through held descriptors:
/// what both the listing client and a receiving daemon pin before they trust a
/// connection.
pub struct Entry {
    /// The held, verified incarnation directory.
    pub dir: File,
    pub selector: String,
    pub key: VerifyingKey,
    pub pid: u32,
    pub scope: LocalPrincipal,
}

impl Entry {
    /// The dedicated listener's socket, through the held directory.
    pub fn socket_path(&self) -> PathBuf {
        fsx::through(&self.dir, SOCKET_FILE)
    }
}

/// Open and verify the incarnation `selector` of the registry `root`: its
/// directory, registration, token and socket. Selectors that do not name exactly
/// one such entry are refused; the scope is never a way to pick one.
pub fn open_entry(root: &File, selector: &str) -> Result<Entry, Refusal> {
    if super::wire::decode_hex::<16>(selector).is_none() {
        return Err(Refusal("an unrecognized registration"));
    }
    let name = format!("{INCARNATION_PREFIX}{selector}");
    let dir = fsx::open_dir(&fsx::through(root, &name))?;
    fsx::check_dir(&dir, DirPolicy::Private)?;
    let (key, pid, scope) = read_registration(&dir, selector)?;
    // The token must be a private regular file even though no reader opens it.
    let token = fsx::open_regular(&fsx::through(&dir, TOKEN_FILE))?;
    fsx::check_private_file(&token, MAX_REGISTRATION_BYTES)?;
    fsx::check_socket(&fsx::through(&dir, SOCKET_FILE))?;
    Ok(Entry {
        dir,
        selector: selector.to_owned(),
        key,
        pid,
        scope,
    })
}

/// Read and validate `registration.json` from the opened incarnation directory.
fn read_registration(
    dir: &File,
    selector: &str,
) -> Result<(VerifyingKey, u32, LocalPrincipal), Refusal> {
    let file = fsx::open_regular(&fsx::through(dir, REGISTRATION_FILE))?;
    fsx::check_private_file(&file, MAX_REGISTRATION_BYTES)?;
    let mut body = Vec::new();
    file.take(MAX_REGISTRATION_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|_| fsx::IO)?;
    if body.len() as u64 > MAX_REGISTRATION_BYTES {
        return Err(Refusal("a file larger than the allowed size"));
    }
    let record: Record =
        serde_json::from_slice(&body).map_err(|_| Refusal("an unreadable registration"))?;
    let unrecognized = Refusal("an unrecognized registration");
    if record.v != REGISTRATION_FORMAT || record.pid == 0 || record.selector != selector {
        return Err(unrecognized);
    }
    let scope = scope_principal(&record.scope).ok_or(unrecognized)?;
    let key = super::wire::decode_hex::<32>(&record.public_key)
        .and_then(|bytes| VerifyingKey::from_bytes(&bytes).ok())
        .ok_or(unrecognized)?;
    Ok((key, record.pid, scope))
}

/// Where the registry lives: `$XDG_RUNTIME_DIR/rustain/sessions`, else a
/// private `run/sessions` under the account's rustain data directory. Never a
/// workspace or a shared temporary path.
pub fn base_path() -> anyhow::Result<PathBuf> {
    let xdg = crate::infrastructure::utils::env_var_raw("XDG_RUNTIME_DIR");
    let data = crate::infrastructure::paths::data_dir_path()?;
    base_from(xdg.as_deref(), &data).map_err(anyhow::Error::from)
}

/// [`base_path`] over explicit inputs.
pub fn base_from(xdg_runtime_dir: Option<&str>, data_dir: &Path) -> Result<PathBuf, Refusal> {
    match xdg_runtime_dir.filter(|value| !value.is_empty()) {
        Some(xdg) => {
            let xdg = Path::new(xdg);
            if !xdg.is_absolute() {
                return Err(Refusal("XDG_RUNTIME_DIR is not an absolute path"));
            }
            Ok(xdg.join("rustain").join("sessions"))
        }
        None => Ok(data_dir.join("run").join("sessions")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Zone {
    Prefix,
    Parent,
    Registry,
}

/// Why the registry root cannot be used. It names the failing component of the
/// location the operator supplied and how to correct it, for the operator's own
/// terminal and log. A name found inside the registry is never part of it, and a
/// surface a model reads shows only [`Self::reason`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootRefusal {
    pub reason: Refusal,
    place: Option<Place>,
}

/// The component of the supplied location at which the walk stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    path: PathBuf,
    spot: Spot,
}

/// Where a component of the walk stands in the supplied location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Spot {
    /// Components below `/`; 0 is `/` itself.
    depth: usize,
    zone: Zone,
    /// The component is an accepted link, and the walk is in its target.
    in_link_target: bool,
}

impl RootRefusal {
    fn at(reason: Refusal, base: &Path, spot: Spot) -> Self {
        Self {
            reason,
            place: Some(Place {
                path: base.components().take(spot.depth + 1).collect(),
                spot,
            }),
        }
    }
}

impl From<Refusal> for RootRefusal {
    fn from(reason: Refusal) -> Self {
        Self {
            reason,
            place: None,
        }
    }
}

impl std::fmt::Display for RootRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(place) = &self.place else {
            return write!(f, "{}", self.reason);
        };
        // `Debug` quotes the path and escapes control characters.
        write!(f, "{:?}", place.path)?;
        if place.spot.in_link_target {
            f.write_str(" (in the target of this link)")?;
        }
        write!(f, ": {}", self.reason)?;
        if self.reason == fsx::IO {
            return Ok(());
        }
        f.write_str(match place.spot.zone {
            Zone::Registry => {
                "; it must be a real directory owned by you, with mode 0700 and no access \
                 control list"
            }
            Zone::Prefix | Zone::Parent => {
                "; it must belong to you or root, and nobody else may be able to replace it or \
                 what it holds. Correct it, or set XDG_RUNTIME_DIR to a private directory"
            }
        })
    }
}

impl std::error::Error for RootRefusal {}

/// Open the registry root through verified descriptors, from `/` down. Returns
/// `Ok(None)` when it does not exist and `create` is false: absence is an empty
/// list, never permission to create anything.
///
/// Every component of `base`, from `/`, is opened through the previous held
/// descriptor and judged on the open descriptor. A link is followed (by walking
/// its target the same way) only in the prefix and only when no other account can
/// redirect it; the registry and its parent must be real directories. The last
/// component is the registry (owned, 0700, no ACL); earlier ones must not be
/// replaceable by other accounts.
///
/// Publishing and listing both enter here, so neither runs as `overflow_uid`, not
/// even to report an empty list.
pub fn open_root(
    base: &Path,
    create: bool,
    overflow_uid: u32,
) -> Result<Option<File>, RootRefusal> {
    fsx::check_own_uid(overflow_uid)?;
    if !base.is_absolute()
        || !base
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
    {
        return Err(Refusal("the registry location is not a plain absolute path").into());
    }
    let parts: Vec<OsString> = base
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_owned()),
            _ => None,
        })
        .collect();
    if parts.len() < 3 {
        return Err(Refusal("the registry location is too shallow").into());
    }
    // Walk the supplied path from `/`, one verified descriptor at a time. The last
    // two components (the registry and its parent) must be real directories. An
    // earlier component may be a link only if no other account can redirect it:
    // the link is owned by root or us and its parent is not group/other writable
    // (`/var/run` -> `/run`). Its target is walked the same way, never resolved by
    // the kernel; `..`, a long chain or any other link is refused.
    let filesystem_root = Spot {
        depth: 0,
        zone: Zone::Prefix,
        in_link_target: false,
    };
    let mut dir =
        open_filesystem_root().map_err(|reason| RootRefusal::at(reason, base, filesystem_root))?;
    let count = parts.len();
    let mut queue: std::collections::VecDeque<(OsString, Spot)> = parts
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            let zone = if index + 1 == count {
                Zone::Registry
            } else if index + 2 == count {
                Zone::Parent
            } else {
                Zone::Prefix
            };
            let spot = Spot {
                depth: index + 1,
                zone,
                in_link_target: false,
            };
            (name, spot)
        })
        .collect();
    let mut links = 0;
    while let Some((name, spot)) = queue.pop_front() {
        let step = descend(&dir, &name, spot.zone, create, &mut links)
            .map_err(|reason| RootRefusal::at(reason, base, spot))?;
        match step {
            Step::Into(next) => dir = next,
            Step::Absent => return Ok(None),
            Step::Follow { restart, target } => {
                if let Some(root) = restart {
                    dir = root;
                }
                // The target's components are not the operator's words: they keep
                // the place of the link that led to them.
                let spot = Spot {
                    in_link_target: true,
                    ..spot
                };
                for name in target.into_iter().rev() {
                    queue.push_front((name, spot));
                }
            }
        }
    }
    Ok(Some(dir))
}

/// What opening one component of the walk led to.
enum Step {
    /// The verified directory to continue from.
    Into(File),
    /// It does not exist, and nothing may be created.
    Absent,
    /// An accepted link: walk `target` next, from `restart` if it is absolute.
    Follow {
        restart: Option<File>,
        target: Vec<OsString>,
    },
}

fn open_filesystem_root() -> Result<File, Refusal> {
    let root = fsx::open_dir(Path::new("/"))?;
    fsx::check_dir(&root, DirPolicy::Ancestor)?;
    Ok(root)
}

/// Open and judge `name` in the verified directory `dir`.
fn descend(
    dir: &File,
    name: &OsString,
    zone: Zone,
    create: bool,
    links: &mut usize,
) -> Result<Step, Refusal> {
    let child = fsx::through(dir, name);
    let mut made_here = false;
    if create {
        match DirBuilder::new().mode(0o700).create(&child) {
            Ok(()) => made_here = true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    let next = match fsx::open_dir(&child) {
        Ok(next) => next,
        Err(refusal) if !create && refusal == fsx::MISSING => return Ok(Step::Absent),
        Err(refusal) => {
            let is_link =
                std::fs::symlink_metadata(&child).is_ok_and(|meta| meta.file_type().is_symlink());
            if zone != Zone::Prefix || !is_link {
                return Err(refusal);
            }
            return follow_link(dir, &child, links);
        }
    };
    if made_here {
        // Our own fresh directory: only undo a restrictive umask.
        next.set_permissions(Permissions::from_mode(0o700))?;
    }
    let policy = if zone == Zone::Registry {
        DirPolicy::Private
    } else {
        DirPolicy::Ancestor
    };
    fsx::check_dir(&next, policy)?;
    Ok(Step::Into(next))
}

/// Accept the link `child` of `dir` only if no other account can redirect it.
fn follow_link(dir: &File, child: &Path, links: &mut usize) -> Result<Step, Refusal> {
    *links += 1;
    if *links > 8 {
        return Err(Refusal("too many links in the registry path"));
    }
    let owner = std::fs::symlink_metadata(child)?.uid();
    let parent_mode = dir.metadata()?.mode();
    if (owner != 0 && owner != fsx::euid()) || parent_mode & 0o022 != 0 {
        return Err(Refusal(
            "a link that another account owns or could replace in its directory",
        ));
    }
    let link = std::fs::read_link(child)?;
    let mut target = Vec::new();
    for part in link.components() {
        match part {
            Component::Normal(name) => target.push(name.to_owned()),
            Component::RootDir => {}
            _ => return Err(Refusal("a link with a non-plain target")),
        }
    }
    if target.is_empty() {
        return Err(Refusal("a link with a non-plain target"));
    }
    let restart = if link.is_absolute() {
        Some(open_filesystem_root()?)
    } else {
        None
    };
    Ok(Step::Follow { restart, target })
}

/// A fixed-format incarnation directory name: `s-` and 32 lowercase hex digits.
pub fn is_incarnation_name(name: &str) -> bool {
    name.strip_prefix(INCARNATION_PREFIX)
        .is_some_and(|id| super::wire::decode_hex::<16>(id).is_some())
}

/// Registry entry names inside an opened root, bounded by [`MAX_CANDIDATES`].
/// Returns the fixed-format names and whether more existed than were returned.
/// `out_of_time` ends the scan early; the caller, who owns the clock, asks it again.
pub fn candidate_names(
    root: &File,
    out_of_time: impl Fn() -> bool,
) -> Result<(Vec<String>, bool), Refusal> {
    // Bound the raw scan too, so a flood of junk names cannot spin the lister.
    const MAX_SCANNED: usize = 4096;
    let mut names = Vec::new();
    let mut truncated = false;
    let mut scanned = 0usize;
    for entry in std::fs::read_dir(fsx::through(root, "."))? {
        if out_of_time() {
            break;
        }
        let entry = entry?;
        scanned += 1;
        if scanned > MAX_SCANNED {
            truncated = true;
            break;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_incarnation_name(&name) {
            continue;
        }
        if names.len() == MAX_CANDIDATES {
            truncated = true;
            break;
        }
        names.push(name);
    }
    names.sort();
    Ok((names, truncated))
}

/// One daemon's presence: its private directory, held lifecycle lock and the
/// descriptor it publishes. Dropping it withdraws the presence.
pub struct Publication {
    root: File,
    name: String,
    dir: File,
    lock: Option<File>,
    withdrawn: bool,
}

impl Publication {
    /// Create this incarnation's private directory, lock and token, and bind its
    /// listener inside it. Nothing is listed yet: call [`Self::publish`] once the
    /// listener is being served. Stale entries of dead daemons are reaped under
    /// the registry lock first.
    pub fn create(
        base: &Path,
        incarnation: &Incarnation,
    ) -> Result<(Self, UnixListener), RootRefusal> {
        Self::create_as(base, incarnation, fsx::overflow_uid())
    }

    /// [`Self::create`] with the overflow UID given.
    pub fn create_as(
        base: &Path,
        incarnation: &Incarnation,
        overflow_uid: u32,
    ) -> Result<(Self, UnixListener), RootRefusal> {
        let root = open_root(base, true, overflow_uid)?
            .ok_or(Refusal("the registry could not be created"))?;
        Ok(Self::create_in(root, incarnation)?)
    }

    /// [`Self::create`] in an opened registry. Its refusals concern this
    /// incarnation's own new entry and name no component of the location.
    fn create_in(root: File, incarnation: &Incarnation) -> Result<(Self, UnixListener), Refusal> {
        let registry_lock = open_registry_lock(&root)?;
        fsx::lock_exclusive(&registry_lock)?;
        reap_stale(&root);

        let name = incarnation.directory_name();
        let dir = fsx::create_private_dir(&fsx::through(&root, &name))?;
        let lock = fsx::create_private_file(&fsx::through(&dir, LOCK_FILE))?;
        if !fsx::try_lock_exclusive(&lock)? {
            return Err(Refusal("the new incarnation is already locked"));
        }
        let mut token = fsx::create_private_file(&fsx::through(&dir, TOKEN_FILE))?;
        token
            .write_all(hex::encode(incarnation.seed).as_bytes())
            .map_err(|_| Refusal("a filesystem error"))?;
        drop(token);

        let mut publication = Self {
            root,
            name,
            dir,
            lock: Some(lock),
            withdrawn: false,
        };
        // The registry lock is released when `registry_lock` drops at the end of
        // this function: the incarnation lock is already held, so a concurrent
        // reaper sees this directory as live.
        let socket_path = fsx::through(&publication.dir, SOCKET_FILE);
        let listener = match UnixListener::bind(&socket_path) {
            Ok(listener) => listener,
            Err(error) => {
                publication.withdraw();
                return Err(error.into());
            }
        };
        let restrict = std::fs::set_permissions(&socket_path, Permissions::from_mode(0o600));
        if let Err(error) = restrict
            .map_err(Refusal::from)
            .and_then(|()| fsx::check_socket(&socket_path))
        {
            publication.withdraw();
            return Err(error);
        }
        drop(registry_lock);
        Ok((publication, listener))
    }

    /// The verified registry root this publication lives in, for a listener that
    /// opens other sessions' registrations.
    pub fn registry_root(&self) -> std::io::Result<File> {
        self.root.try_clone()
    }

    /// Publish the complete descriptor atomically, last, after the listener can
    /// answer. `scope` is the session's stable scope principal
    /// (`session-<32 hex>`); anything else is refused.
    pub fn publish(
        &self,
        incarnation: &Incarnation,
        pid: u32,
        scope: &LocalPrincipal,
    ) -> Result<(), Refusal> {
        if scope_principal(scope.as_str()).is_none() {
            return Err(Refusal("an unrecognized scope"));
        }
        let record = Record {
            v: REGISTRATION_FORMAT,
            selector: incarnation.selector(),
            public_key: hex::encode(incarnation.public_key().to_bytes()),
            pid,
            scope: scope.as_str().to_owned(),
        };
        let body = serde_json::to_vec(&record).map_err(|_| Refusal("a filesystem error"))?;
        debug_assert!(body.len() as u64 <= MAX_REGISTRATION_BYTES);
        let temporary = fsx::through(&self.dir, REGISTRATION_TMP);
        let mut file = fsx::create_private_file(&temporary)?;
        file.write_all(&body)
            .and_then(|()| file.sync_all())
            .map_err(|_| Refusal("a filesystem error"))?;
        drop(file);
        std::fs::rename(&temporary, fsx::through(&self.dir, REGISTRATION_FILE))?;
        Ok(())
    }

    /// Withdraw presence: unpublish first, then remove only the files this
    /// incarnation created and its own directory. Unrecognized content is left
    /// alone (the directory removal simply fails).
    pub fn withdraw(&mut self) {
        if self.withdrawn {
            return;
        }
        self.withdrawn = true;
        remove_known_files(&self.dir);
        let _ = std::fs::remove_dir(fsx::through(&self.root, &self.name));
        self.lock = None;
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        self.withdraw();
    }
}

fn open_registry_lock(root: &File) -> Result<File, Refusal> {
    let path = fsx::through(root, REGISTRY_LOCK);
    match fsx::create_private_file(&path) {
        Ok(file) => Ok(file),
        Err(_) => {
            let file = fsx::open_regular(&path)?;
            fsx::check_private_file(&file, 0)?;
            Ok(file)
        }
    }
}

/// Remove the files an incarnation creates, in unpublish-first order. Each name
/// is removed without following it and failures are ignored: only the exact
/// known names are touched, never a directory or anything unrecognized.
fn remove_known_files(dir: &File) {
    for name in [
        REGISTRATION_FILE,
        REGISTRATION_TMP,
        TOKEN_FILE,
        SOCKET_FILE,
        LOCK_FILE,
    ] {
        let _ = std::fs::remove_file(fsx::through(dir, name));
    }
}

/// Reap incarnation directories whose daemon is gone: fixed-format names whose
/// directory verifies as private and whose lifecycle lock nobody holds. Only the
/// known files and the then-empty directory are removed; an entry that does not
/// verify, or holds anything else, is left exactly as found.
fn reap_stale(root: &File) {
    let Ok((names, _)) = candidate_names(root, || false) else {
        return;
    };
    for name in names {
        let Ok(dir) = fsx::open_dir(&fsx::through(root, &name)) else {
            continue;
        };
        if fsx::check_dir(&dir, DirPolicy::Private).is_err() {
            continue;
        }
        let Ok(lock) = fsx::open_regular(&fsx::through(&dir, LOCK_FILE)) else {
            continue;
        };
        if fsx::check_private_file(&lock, 0).is_err() {
            continue;
        }
        if !matches!(fsx::try_lock_exclusive(&lock), Ok(true)) {
            continue;
        }
        // Held lock or not, only an entry that proves it is one of ours is touched.
        if !is_own_incarnation(&dir, &name) {
            continue;
        }
        remove_known_files(&dir);
        let _ = std::fs::remove_dir(fsx::through(root, &name));
    }
}

/// Whether every reserved name in `dir` is what an incarnation named `name`
/// creates: a private token holding a 32-byte hex seed, a private socket (if
/// present), and a registration and a registration temporary (if present) that parse and are bound to that
/// seed and to `name`. A reserved name of another type, owner, mode or content
/// means this is not ours to delete from.
fn is_own_incarnation(dir: &File, name: &str) -> bool {
    let Some(selector) = name.strip_prefix(INCARNATION_PREFIX) else {
        return false;
    };
    let Ok(mut token) = fsx::open_regular(&fsx::through(dir, TOKEN_FILE)) else {
        return false;
    };
    if fsx::check_private_file(&token, 65).is_err() {
        return false;
    }
    let mut text = String::new();
    if std::io::Read::read_to_string(&mut token, &mut text).is_err() {
        return false;
    }
    let Some(seed) = super::wire::decode_hex::<32>(text.trim_end()) else {
        return false;
    };
    let public = hex::encode(SigningKey::from_bytes(&seed).verifying_key().to_bytes());

    for file_name in [REGISTRATION_FILE, REGISTRATION_TMP] {
        match fsx::open_regular(&fsx::through(dir, file_name)) {
            Ok(mut file) => {
                if fsx::check_private_file(&file, MAX_REGISTRATION_BYTES).is_err() {
                    return false;
                }
                let mut body = Vec::new();
                if std::io::Read::read_to_end(&mut file, &mut body).is_err() {
                    return false;
                }
                // The temporary is deleted only if its content proves it is this
                // incarnation's own half-published descriptor.
                match serde_json::from_slice::<Record>(&body) {
                    Ok(record) if record.selector == selector && record.public_key == public => {}
                    _ => return false,
                }
            }
            Err(refusal) if refusal == fsx::MISSING => {}
            Err(_) => return false,
        }
    }
    match std::fs::symlink_metadata(fsx::through(dir, SOCKET_FILE)) {
        Ok(_) => fsx::check_socket(&fsx::through(dir, SOCKET_FILE)).is_ok(),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

#[cfg(test)]
impl Incarnation {
    /// The right process with the wrong key: same selector, fresh signing key.
    pub(crate) fn impostor_of(&self) -> Incarnation {
        let mut seed = [0u8; 32];
        OsRng.fill_bytes(&mut seed);
        Incarnation {
            id: self.id,
            seed,
            key: SigningKey::from_bytes(&seed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("rustain").join("sessions");
        (tmp, base)
    }

    #[test]
    fn registry_location_follows_xdg_else_the_private_data_directory() {
        let data = Path::new("/data/rustain");
        assert_eq!(
            base_from(Some("/run/user/1000"), data).unwrap(),
            Path::new("/run/user/1000/rustain/sessions")
        );
        assert_eq!(
            base_from(None, data).unwrap(),
            Path::new("/data/rustain/run/sessions")
        );
        assert_eq!(
            base_from(Some(""), data).unwrap(),
            Path::new("/data/rustain/run/sessions")
        );
        assert!(
            base_from(Some("relative/dir"), data).is_err(),
            "a relative XDG_RUNTIME_DIR is unsafe, never silently replaced"
        );
    }

    #[tokio::test]
    async fn stale_entries_are_reaped_but_live_and_unrecognized_ones_are_not() {
        let (_tmp, base) = base();
        let live = Incarnation::new();
        let (_live_pub, _live_listener) = Publication::create(&base, &live).unwrap();

        // A crashed daemon: lock released, nothing withdrawn.
        let crashed = Incarnation::new();
        let (mut crashed_pub, crashed_listener) = Publication::create(&base, &crashed).unwrap();
        drop(crashed_listener);
        crashed_pub.lock = None;
        crashed_pub.withdrawn = true;
        let crashed_dir = base.join(crashed.directory_name());
        std::fs::write(crashed_dir.join("notes.txt"), b"not ours").unwrap();

        // A fully stale one with nothing unrecognized inside.
        let gone = Incarnation::new();
        let (mut gone_pub, gone_listener) = Publication::create(&base, &gone).unwrap();
        drop(gone_listener);
        gone_pub.lock = None;
        gone_pub.withdrawn = true;
        let gone_dir = base.join(gone.directory_name());

        // Entries that are not incarnation directories, or do not verify.
        std::fs::create_dir(base.join("keep-me")).unwrap();
        std::fs::write(base.join("keep-me").join("data"), b"mine").unwrap();
        let loose = Incarnation::new();
        let loose_dir = base.join(loose.directory_name());
        std::fs::create_dir(&loose_dir).unwrap();
        std::fs::set_permissions(&loose_dir, Permissions::from_mode(0o755)).unwrap();
        std::fs::write(loose_dir.join("lock"), b"").unwrap();

        let fresh = Incarnation::new();
        let (_fresh_pub, _fresh_listener) = Publication::create(&base, &fresh).unwrap();

        assert!(
            base.join(live.directory_name()).is_dir(),
            "a live lock is never reaped"
        );
        assert!(
            !gone_dir.exists(),
            "a stale, fully known directory is removed"
        );
        assert!(
            crashed_dir.is_dir(),
            "a directory with foreign content stays"
        );
        assert_eq!(
            std::fs::read(crashed_dir.join("notes.txt")).unwrap(),
            b"not ours"
        );
        assert!(!crashed_dir.join("registration.json").exists());
        assert_eq!(
            std::fs::read(base.join("keep-me").join("data")).unwrap(),
            b"mine"
        );
        assert!(
            loose_dir.join("lock").exists(),
            "an unverified directory is not touched"
        );
    }

    #[tokio::test]
    async fn a_registration_temporary_is_removed_only_when_its_content_proves_it_ours() {
        let (_tmp, base) = base();
        let make_crashed = |incarnation: &Incarnation| {
            let (mut publication, listener) = Publication::create(&base, incarnation).unwrap();
            drop(listener);
            publication.lock = None;
            publication.withdrawn = true;
            base.join(incarnation.directory_name())
        };

        // Foreign content at the reserved temporary name: the whole entry stays.
        let foreign = Incarnation::new();
        let foreign_dir = make_crashed(&foreign);
        std::fs::write(foreign_dir.join(REGISTRATION_TMP), b"someone else's file").unwrap();
        std::fs::set_permissions(
            foreign_dir.join(REGISTRATION_TMP),
            Permissions::from_mode(0o600),
        )
        .unwrap();

        // The incarnation's own half-published descriptor: reaped with the entry.
        let own = Incarnation::new();
        let own_dir = make_crashed(&own);
        let record = Record {
            v: REGISTRATION_FORMAT,
            selector: own.selector(),
            public_key: hex::encode(own.public_key().to_bytes()),
            pid: 1,
            scope: format!("{SESSION_PRINCIPAL_PREFIX}{}", "ab".repeat(16)),
        };
        std::fs::write(
            own_dir.join(REGISTRATION_TMP),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        std::fs::set_permissions(
            own_dir.join(REGISTRATION_TMP),
            Permissions::from_mode(0o600),
        )
        .unwrap();

        let fresh = Incarnation::new();
        let (_publication, _listener) = Publication::create(&base, &fresh).unwrap();
        assert_eq!(
            std::fs::read(foreign_dir.join(REGISTRATION_TMP)).unwrap(),
            b"someone else's file"
        );
        assert!(
            foreign_dir.join(TOKEN_FILE).exists(),
            "the entry is left whole"
        );
        assert!(!own_dir.exists(), "a proven half-published entry is reaped");
    }

    #[tokio::test]
    async fn presence_is_withdrawn_in_order_and_leaves_no_trace() {
        let (_tmp, base) = base();
        let incarnation = Incarnation::new();
        let (mut publication, listener) = Publication::create(&base, &incarnation).unwrap();
        let dir = base.join(incarnation.directory_name());
        assert!(
            !dir.join(REGISTRATION_FILE).exists(),
            "nothing is listed before publish"
        );
        publication
            .publish(
                &incarnation,
                std::process::id(),
                &LocalPrincipal::parse(format!("session-{}", "07".repeat(16))).unwrap(),
            )
            .unwrap();
        assert!(dir.join(REGISTRATION_FILE).is_file());
        drop(listener);
        publication.withdraw();
        assert!(!dir.exists());
        publication.withdraw();
    }
}
