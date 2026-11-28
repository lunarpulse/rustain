//! Only this module publishes a workspace session bucket. Discovery elsewhere
//! remains read-only; a legacy source is copied only with explicit consent.

use std::ffi::CString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};

use super::{COMPLETE, SessionStoreAddress, legacy::LegacySource};

impl SessionStoreAddress {
    /// Open an active store, or atomically activate a genuinely new one.
    /// Existing history requires the explicit offline upgrade command instead.
    pub(crate) fn open_or_create(&self, writable_roots: &[PathBuf]) -> Result<PathBuf> {
        self.activate(writable_roots, false)
    }

    /// Caller has confirmed the offline upgrade contract and excluded a known
    /// live daemon. The pinned legacy source is rechecked under the upgrade lock.
    pub(crate) fn upgrade_quiescent(&self, writable_roots: &[PathBuf]) -> Result<PathBuf> {
        self.activate(writable_roots, true)
    }

    fn activate(&self, writable_roots: &[PathBuf], allow_import: bool) -> Result<PathBuf> {
        self.validate_binding(self.workspace(), writable_roots)?;
        if self.is_active()? {
            return Ok(self.sessions().to_path_buf());
        }

        let data = open_or_create_data_root(self.data_root())?;
        let namespace = mkdir_child(&data, c"session-stores", true)?;
        let publish_dir = mkdir_child(&namespace, c"v1", true)?;
        self.validate_binding(self.workspace(), writable_roots)?;
        verify_publish_dir(self.version_dir(), &publish_dir)?;
        let key = self.key();
        let _lock = upgrade_lock(&self.version_dir().join(format!(".{key}.lock")))?;
        if self.is_active()? {
            return Ok(self.sessions().to_path_buf());
        }
        let source = LegacySource::inspect(self.workspace())?;
        if source.is_some() && !allow_import {
            bail!(
                "Workspace has a legacy session store; stop existing writers and run `rustain session upgrade-store --ack-offline`."
            );
        }

        let stage_prefix = format!(".stage-{key}-");
        let stage = tempfile::Builder::new()
            .prefix(&stage_prefix)
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir_in(self.version_dir())
            .context("create private session-store stage")?;
        let sessions = stage.path().join("sessions");
        mkdir_private(&sessions)?;
        if let Some(source) = &source {
            source.copy_and_verify(&sessions)?;
        }
        write_record(&stage.path().join("identity"), &self.identity_bytes())?;
        write_record(&stage.path().join("complete"), COMPLETE)?;

        // Both names are one component beneath the same held directory.
        // Never overwrite a divergent or damaged destination.
        self.validate_binding(self.workspace(), writable_roots)?;
        verify_publish_dir(self.version_dir(), &publish_dir)?;
        if let Some(source) = &source {
            source.recheck()?;
        } else {
            ensure!(
                LegacySource::inspect(self.workspace())?.is_none(),
                "legacy session history appeared before an empty store could be published"
            );
        }
        let filename = stage.path().file_name().context("stage has no name")?;
        let stage_name = CString::new(filename.as_bytes())?;
        let bucket_name = CString::new(key)?;
        publish_noreplace(&publish_dir, &stage_name, &bucket_name)
            .context("publish verified session store without replacing an existing bucket")?;
        ensure!(
            self.is_active()?,
            "published session store failed identity validation"
        );
        Ok(self.sessions().to_path_buf())
    }
}

fn open_or_create_data_root(path: &Path) -> Result<File> {
    use std::path::Component;

    let uid = unsafe { libc::geteuid() };
    let mut dir = File::open("/")?;
    let mut remaining = path.components();
    ensure!(
        remaining.next() == Some(Component::RootDir),
        "data root must be absolute"
    );
    let mut remaining = remaining.peekable();
    ensure!(
        remaining.peek().is_some(),
        "filesystem root is not a data root"
    );
    while let Some(component) = remaining.next() {
        let Component::Normal(name) = component else {
            bail!("invalid data root path");
        };
        let name = CString::new(name.as_bytes())?;
        let last = remaining.peek().is_none();
        dir = if last {
            mkdir_child(&dir, &name, false)?
        } else {
            open_dir_child(&dir, &name)?
        };
        let metadata = dir.metadata()?;
        ensure!(
            ((metadata.uid() == uid || !last && metadata.uid() == 0)
                && metadata.mode() & 0o022 == 0)
                || (!last && metadata.uid() == 0 && metadata.mode() & super::STICKY_BIT != 0),
            "session storage data root or ancestor is not owner-controlled"
        );
    }
    Ok(dir)
}

fn mkdir_child(parent: &File, name: &std::ffi::CStr, private: bool) -> Result<File> {
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error).context("create session-store directory");
        }
    }
    let dir = open_dir_child(parent, name)?;
    if private {
        let metadata = dir.metadata()?;
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0,
            "session storage directory is not private"
        );
    }
    Ok(dir)
}

fn open_dir_child(parent: &File, name: &std::ffi::CStr) -> io::Result<File> {
    use std::os::fd::FromRawFd as _;

    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful openat returns an owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn verify_publish_dir(path: &Path, held: &File) -> Result<()> {
    let expected = held.metadata()?;
    let observed = open_private_directory(path)?.metadata()?;
    ensure!(
        expected.dev() == observed.dev() && expected.ino() == observed.ino(),
        "session-store publication directory changed"
    );
    Ok(())
}

fn mkdir_private(path: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err).with_context(|| format!("create {}", path.display())),
    }
    open_private_directory(path)?;
    Ok(())
}

fn open_private_directory(path: &Path) -> Result<File> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("open directory {}", path.display()))?;
    let meta = dir.metadata()?;
    ensure!(
        meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "session storage directory is not private: {}",
        path.display()
    );
    Ok(dir)
}

fn write_record(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("create staged record {}", path.display()))?;
    file.write_all(bytes)?;
    Ok(())
}

fn upgrade_lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("open session-store upgrade lock")?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.mode() & 0o077 == 0
            && meta.nlink() == 1,
        "session-store upgrade lock is not a private regular file"
    );
    loop {
        // Lock release follows ownership of the descriptor, including exit.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error).context("lock workspace session-store upgrade");
        }
    }
}

#[cfg(target_os = "linux")]
fn publish_noreplace(dir: &File, old: &std::ffi::CStr, new: &std::ffi::CStr) -> io::Result<()> {
    let fd = dir.as_raw_fd();
    // SAFETY: names are valid C strings and a single entry below `dir`.
    let result =
        unsafe { libc::renameat2(fd, old.as_ptr(), fd, new.as_ptr(), libc::RENAME_NOREPLACE) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn publish_noreplace(dir: &File, old: &std::ffi::CStr, new: &std::ffi::CStr) -> io::Result<()> {
    let fd = dir.as_raw_fd();
    // SAFETY: names are valid C strings and a single entry below `dir`.
    let result =
        unsafe { libc::renameatx_np(fd, old.as_ptr(), fd, new.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
