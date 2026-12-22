//! Read-only external session-store addressing. Publication is deliberately separate.
//!
//! Keys are the full BLAKE3 digest of the canonical workspace's Unix path bytes.
//! Every process for an installation must use the same trusted data root; changing
//! that root is an offline data move, not an automatic migration.

mod activation;
mod legacy;

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

const IDENTITY_PREFIX: &[u8] = b"rustain-session-store\0\x01";
const COMPLETE: &[u8] = b"rustain-session-store-complete\0\x01";
const STICKY_BIT: u32 = 0o1000;

/// An address is not permission to open or create a store for writing.
#[derive(Debug)]
pub struct SessionStoreAddress {
    workspace: PathBuf,
    workspace_file: File,
    data_root: PathBuf,
    namespace: PathBuf,
    version_dir: PathBuf,
    key: String,
    bucket: PathBuf,
    sessions: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStoreStatus {
    Absent,
    LegacyOnly,
    Active,
}

impl SessionStoreAddress {
    /// Resolve the actual directory supplied by the caller, without creating paths.
    pub fn resolve(workspace: &Path) -> Result<Self> {
        Self::resolve_at(workspace, super::paths::data_dir_path()?)
    }

    pub(crate) fn resolve_at(workspace: &Path, data_root: PathBuf) -> Result<Self> {
        let workspace = fs::canonicalize(workspace)
            .with_context(|| format!("canonicalizing workspace {}", workspace.display()))?;
        let workspace_file = open_directory(&workspace)?;
        ensure!(
            workspace_file.metadata()?.is_dir(),
            "workspace is not a directory"
        );
        ensure!(data_root.is_absolute(), "data root must be absolute");
        ensure!(
            data_root
                .components()
                .all(|c| matches!(c, Component::RootDir | Component::Normal(_))),
            "data root contains ambiguous path components"
        );
        let namespace = data_root.join("session-stores");
        let version_dir = namespace.join("v1");
        let key = blake3::hash(workspace.as_os_str().as_bytes())
            .to_hex()
            .to_string();
        let bucket = version_dir.join(&key);
        let sessions = bucket.join("sessions");
        let address = Self {
            workspace,
            workspace_file,
            data_root,
            namespace,
            version_dir,
            key,
            bucket,
            sessions,
        };
        address.validate_binding(&address.workspace, &[])?;
        Ok(address)
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }
    pub fn data_root(&self) -> &Path {
        &self.data_root
    }
    /// The directory that holds every workspace's session store (`<data>/session-stores`).
    pub fn namespace(&self) -> &Path {
        &self.namespace
    }
    pub fn version_dir(&self) -> &Path {
        &self.version_dir
    }
    pub fn key(&self) -> &str {
        &self.key
    }
    pub fn bucket(&self) -> &Path {
        &self.bucket
    }
    pub fn sessions(&self) -> &Path {
        &self.sessions
    }

    fn identity_bytes(&self) -> Vec<u8> {
        let mut bytes =
            Vec::with_capacity(IDENTITY_PREFIX.len() + self.workspace.as_os_str().as_bytes().len());
        bytes.extend_from_slice(IDENTITY_PREFIX);
        bytes.extend_from_slice(self.workspace.as_os_str().as_bytes());
        bytes
    }

    /// Distinguish absent and legacy-only stores; malformed active state is an error.
    pub fn lookup(&self) -> Result<SessionStoreStatus> {
        self.validate_binding(&self.workspace, &[])?;
        if self.is_active()? {
            return Ok(SessionStoreStatus::Active);
        }
        Ok(
            if legacy::LegacySource::inspect(&self.workspace)?.is_some() {
                SessionStoreStatus::LegacyOnly
            } else {
                SessionStoreStatus::Absent
            },
        )
    }

    fn is_active(&self) -> Result<bool> {
        let Some(bucket) = self.open_private_path(&self.bucket)? else {
            return Ok(false);
        };
        verify_record(&bucket, "identity", &self.identity_bytes())?;
        verify_record(&bucket, "complete", COMPLETE)?;
        let sessions = open_child(&bucket, "sessions", true)?
            .context("active session bucket has no sessions directory")?;
        verify_private(&sessions, true)?;
        ensure!(
            sessions.metadata()?.dev() == bucket.metadata()?.dev(),
            "mount boundary at the active sessions directory"
        );
        for entry in fs::read_dir(&self.bucket)? {
            let name = entry?.file_name();
            ensure!(
                name == "identity" || name == "complete" || name == "sessions",
                "unrecognized entry in active session bucket: {:?}",
                name
            );
        }
        Ok(true)
    }

    /// Non-mutating location for a reader. An unactivated legacy store is
    /// reported explicitly rather than read as trusted state or as empty.
    pub(crate) fn readable_sessions(&self) -> Result<PathBuf> {
        match self.lookup()? {
            SessionStoreStatus::Absent | SessionStoreStatus::Active => Ok(self.sessions.clone()),
            SessionStoreStatus::LegacyOnly => bail!(
                "Workspace has a legacy session store; stop existing writers and run `rustain session upgrade-store --ack-offline`."
            ),
        }
    }

    /// Check the actual runner workspace and *all* effective writable roots against
    /// the complete shared namespace. Call immediately before use and whenever the
    /// held sandbox ceiling or workspace changes. Callers must additionally compare
    /// against the descriptors actually handed to Landlock, not stale path spellings.
    pub fn validate_binding(
        &self,
        actual_workspace: &Path,
        writable_roots: &[PathBuf],
    ) -> Result<()> {
        let current = open_directory(&self.workspace)?;
        ensure!(
            same_file(&self.workspace_file.metadata()?, &current.metadata()?),
            "owning workspace changed since session address resolution"
        );
        let nearest = self.open_private_path(&self.namespace)?;
        let (anchor, projected) = match nearest {
            Some(dir) => (dir, self.namespace.clone()),
            None => {
                let mut path = self.namespace.as_path();
                loop {
                    path = path.parent().context("no existing data-root ancestor")?;
                    if let Some(dir) = self.open_private_path(path)? {
                        break (dir, self.namespace.clone());
                    }
                }
            }
        };
        verify_local_filesystem(&anchor)?;
        reject_ambiguous_mounts(&anchor, &projected)?;
        let actual = fs::canonicalize(actual_workspace).with_context(|| {
            format!(
                "canonicalizing actual workspace {}",
                actual_workspace.display()
            )
        })?;
        ensure!(
            fs::metadata(&actual)?.is_dir(),
            "actual workspace is not a directory"
        );
        check_separate(&projected, &actual)?;
        for root in writable_roots {
            let root = fs::canonicalize(root).with_context(|| {
                format!("canonicalizing effective writable root {}", root.display())
            })?;
            check_separate(&projected, &root)?;
        }
        Ok(())
    }

    /// The directory that passed separation must be the object passed to the
    /// worker, not a pathname reopened after verification.
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    pub(crate) fn verify_held_workspace(&self, actual: &Path, file: &File) -> Result<()> {
        let fd = format!("/proc/self/fd/{}", file.as_raw_fd());
        let before = fs::read_link(&fd)?;
        ensure!(
            before == actual,
            "held workspace does not match its canonical path"
        );
        let held = file.metadata()?;
        ensure!(held.is_dir(), "held workspace is not a directory");
        self.validate_binding(actual, &[])?;
        let observed = open_directory(actual)?.metadata()?;
        ensure!(
            same_file(&held, &observed) && fs::read_link(fd)? == before,
            "workspace object changed while checking the storage boundary"
        );
        Ok(())
    }

    // Walk from / with O_NOFOLLOW. Missing is distinct from any other error.
    // Ancestors must not be replaceable by untrusted users; the protected
    // namespace and everything beneath it must be private to the effective user.
    fn open_private_path(&self, path: &Path) -> Result<Option<File>> {
        let mut dir = open_directory(Path::new("/"))?;
        verify_ancestor(&dir)?;
        let mut current = PathBuf::from("/");
        let mut namespace_dev = None;
        for component in path.components() {
            let Component::Normal(name) = component else {
                ensure!(
                    matches!(component, Component::RootDir),
                    "ambiguous protected path"
                );
                continue;
            };
            current.push(name);
            let Some(next) = open_child(&dir, name, true)? else {
                return Ok(None);
            };
            if current.starts_with(&self.namespace) {
                verify_private(&next, true)?;
            } else {
                verify_ancestor(&next)?;
            }
            if current.starts_with(&self.namespace) {
                let dev = next.metadata()?.dev();
                match namespace_dev {
                    None => namespace_dev = Some(dev),
                    Some(expected) => ensure!(
                        dev == expected,
                        "mount boundary in protected session namespace"
                    ),
                }
            }
            dir = next;
        }
        Ok(Some(dir))
    }
}

fn open_directory(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("opening directory {}", path.display()))
}

fn open_child(
    parent: &File,
    name: impl AsRef<std::ffi::OsStr>,
    directory: bool,
) -> Result<Option<File>> {
    let name = CString::new(name.as_ref().as_bytes()).context("NUL in path component")?;
    let flags = libc::O_RDONLY
        | libc::O_CLOEXEC
        | libc::O_NOFOLLOW
        | libc::O_NONBLOCK
        | if directory { libc::O_DIRECTORY } else { 0 };
    // SAFETY: the parent descriptor and NUL-terminated component remain valid.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(error).context("opening protected path component without following links");
    }
    // SAFETY: openat returned a new owned descriptor.
    Ok(Some(unsafe { File::from_raw_fd(fd) }))
}

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

fn verify_ancestor(file: &File) -> Result<()> {
    let m = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        m.is_dir()
            && ((m.uid() == 0 || m.uid() == uid) && m.mode() & 0o022 == 0
                || m.uid() == 0 && m.mode() & STICKY_BIT != 0),
        "protected storage ancestor is not safely owned or is writable by others"
    );
    Ok(())
}

fn verify_private(file: &File, directory: bool) -> Result<()> {
    let m = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        m.uid() == uid && m.mode() & 0o077 == 0,
        "protected storage is not privately owned and accessible only to its owner"
    );
    ensure!(
        if directory {
            m.is_dir()
        } else {
            m.is_file() && m.nlink() == 1
        },
        "protected storage has an invalid file type or link count"
    );
    Ok(())
}

fn verify_record(bucket: &File, name: &str, expected: &[u8]) -> Result<()> {
    let mut file =
        open_child(bucket, name, false)?.with_context(|| format!("missing {name} record"))?;
    verify_private(&file, false)?;
    ensure!(
        file.metadata()?.len() == expected.len() as u64,
        "invalid {name} record length"
    );
    let mut bytes = Vec::with_capacity(expected.len());
    file.read_to_end(&mut bytes)?;
    ensure!(bytes == expected, "invalid or mismatched {name} record");
    Ok(())
}

fn check_separate(namespace: &Path, other: &Path) -> Result<()> {
    ensure!(
        !namespace.starts_with(other) && !other.starts_with(namespace),
        "writable root {} overlaps protected session namespace {}",
        other.display(),
        namespace.display()
    );
    // Compare inode ancestry as well as names, including the namespace's nearest
    // existing ancestor when the namespace has not yet been created.
    let mut n = namespace;
    while !n.exists() {
        n = n.parent().context("no existing namespace ancestor")?;
    }
    let namespace_exists = n == namespace;
    let other_meta = fs::metadata(other)?;
    if namespace_exists {
        for ancestor in namespace.ancestors() {
            if same_file(&fs::metadata(ancestor)?, &other_meta) {
                bail!("writable root aliases a session namespace ancestor");
            }
        }
        let namespace_meta = fs::metadata(namespace)?;
        for ancestor in other.ancestors() {
            if same_file(&fs::metadata(ancestor)?, &namespace_meta) {
                bail!("writable root aliases the session namespace");
            }
        }
    } else {
        // An alias to an existing ancestor could expose the future namespace.
        for ancestor in n.ancestors() {
            if same_file(&fs::metadata(ancestor)?, &other_meta) {
                bail!("writable root aliases a future session namespace ancestor");
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn verify_local_filesystem(file: &File) -> Result<()> {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: stat points to writable storage and the descriptor is live.
    ensure!(
        unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } == 0,
        "cannot identify protected storage filesystem: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: successful fstatfs initialized the structure.
    let kind = unsafe { stat.assume_init() }.f_type as u64;
    ensure!(
        matches!(
            kind,
            0xef53 | 0x58465342 | 0x9123683e | 0x01021994 | 0x2fc12fc1
        ),
        "unsupported or indeterminate protected storage filesystem (type {kind:#x}); use a supported local filesystem"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
fn verify_local_filesystem(file: &File) -> Result<()> {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: stat points to writable storage and the descriptor is live.
    ensure!(
        unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } == 0,
        "cannot identify protected storage filesystem: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: successful fstatfs initialized the structure and f_fstypename is NUL terminated.
    let stat = unsafe { stat.assume_init() };
    let name = unsafe { std::ffi::CStr::from_ptr(stat.f_fstypename.as_ptr()) }.to_bytes();
    ensure!(
        matches!(name, b"apfs" | b"hfs" | b"ufs"),
        "unsupported protected storage filesystem"
    );
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn verify_local_filesystem(_: &File) -> Result<()> {
    bail!("protected session storage filesystem cannot be validated on this platform")
}

#[cfg(target_os = "linux")]
fn reject_ambiguous_mounts(file: &File, namespace: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStringExt as _;

    fn decode_path(mut raw: &[u8]) -> Result<PathBuf> {
        let mut decoded = Vec::with_capacity(raw.len());
        while let Some((&head, rest)) = raw.split_first() {
            raw = rest;
            if head != b'\\' {
                decoded.push(head);
                continue;
            }
            let digits = raw.get(..3).context("invalid mountinfo path escape")?;
            ensure!(
                digits[0].is_ascii_digit()
                    && digits[0] <= b'3'
                    && digits[1..].iter().all(|byte| (b'0'..=b'7').contains(byte)),
                "invalid mountinfo path escape"
            );
            decoded.push((digits[0] - b'0') * 64 + (digits[1] - b'0') * 8 + (digits[2] - b'0'));
            raw = &raw[3..];
        }
        Ok(std::ffi::OsString::from_vec(decoded).into())
    }

    let fd = file.as_raw_fd();
    let fdinfo = fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))?;
    let anchor_mount = fdinfo
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .map(str::trim)
        .context("cannot identify the protected storage mount")?
        .as_bytes();
    let mounts = fs::read("/proc/self/mountinfo").context("reading mount topology")?;
    fn fields(line: &[u8]) -> Option<[&[u8]; 5]> {
        let mut fields = line.split(|byte| *byte == b' ');
        Some([
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
        ])
    }
    let [_, _, anchor_dev, anchor_root, anchor_mount_path] = mounts
        .split(|b| *b == b'\n')
        .filter_map(fields)
        .find(|entry| entry[0] == anchor_mount)
        .context("protected storage mount disappeared")?;
    let anchor_mount_path = decode_path(anchor_mount_path)?;
    let backing_root = decode_path(anchor_root)?.join(
        namespace
            .strip_prefix(&anchor_mount_path)
            .context("protected storage path does not match the held mount")?,
    );
    for [id, _, dev, root, path] in mounts.split(|b| *b == b'\n').filter_map(fields) {
        if id == anchor_mount {
            continue;
        }
        let mount_path = decode_path(path)?;
        ensure!(
            !mount_path.starts_with(namespace),
            "mount inside protected session storage"
        );
        if dev == anchor_dev {
            let root = decode_path(root)?;
            ensure!(
                !backing_root.starts_with(&root) && !root.starts_with(&backing_root),
                "protected session storage has an overlapping filesystem mount alias"
            );
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn reject_ambiguous_mounts(file: &File, namespace: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let dev = file.metadata()?.dev();
    // SAFETY: a null buffer requests the number of mounted filesystems.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    ensure!(count > 0, "cannot read mount topology");
    let capacity = (count as usize)
        .checked_add(16)
        .context("mount count overflow")?;
    let size = capacity
        .checked_mul(std::mem::size_of::<libc::statfs>())
        .and_then(|n| libc::c_int::try_from(n).ok())
        .context("mount table too large")?;
    let mut mounts = Vec::<std::mem::MaybeUninit<libc::statfs>>::with_capacity(capacity);
    // SAFETY: the allocated buffer holds `size` bytes and getfsstat initializes
    // every entry it reports; the vector's length remains zero.
    let count = unsafe { libc::getfsstat(mounts.as_mut_ptr().cast(), size, libc::MNT_NOWAIT) };
    ensure!(
        count > 0 && (count as usize) < capacity,
        "mount topology changed or could not be read"
    );
    let mut matches = 0;
    for index in 0..count as usize {
        // SAFETY: getfsstat initialized this entry and terminates mount names.
        let mount = unsafe { &*mounts.as_ptr().add(index).cast::<libc::statfs>() };
        let name = unsafe { std::ffi::CStr::from_ptr(mount.f_mntonname.as_ptr()) };
        let path = Path::new(std::ffi::OsStr::from_bytes(name.to_bytes()));
        ensure!(
            path == namespace || !path.starts_with(namespace),
            "mount inside protected session storage"
        );
        if fs::metadata(path)
            .with_context(|| format!("checking mount {}", path.display()))?
            .dev()
            == dev
        {
            matches += 1;
        }
    }
    ensure!(
        matches == 1,
        "protected filesystem has ambiguous mount aliases; use a uniquely mounted local filesystem"
    );
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn reject_ambiguous_mounts(_: &File, _: &Path) -> Result<()> {
    bail!("cannot establish protected session mount-alias separation on this platform")
}
