//! Offline, read-only inventory of a legacy sessions tree. Nothing here recovers a
//! transaction or interprets a pathname found in a record.

use std::path::Path;

#[cfg(unix)]
mod unix {
    use std::collections::BTreeMap;
    use std::ffi::{CStr, CString, OsStr};
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result, bail, ensure};

    const MAX_ENTRIES: usize = 100_000;
    const MAX_FILE: u64 = 128 * 1024 * 1024;
    const MAX_TOTAL: u64 = 4 * 1024 * 1024 * 1024;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Identity {
        dev: u64,
        ino: u64,
        mode: u32,
        uid: u32,
        gid: u32,
        links: u64,
        size: u64,
        mtime: i64,
        mtime_ns: i64,
        ctime: i64,
        ctime_ns: i64,
    }

    impl Identity {
        fn of(file: &File) -> Result<Self> {
            let m = file.metadata()?;
            Ok(Self {
                dev: m.dev(),
                ino: m.ino(),
                mode: m.mode(),
                uid: m.uid(),
                gid: m.gid(),
                links: m.nlink(),
                size: m.len(),
                mtime: m.mtime(),
                mtime_ns: m.mtime_nsec(),
                ctime: m.ctime(),
                ctime_ns: m.ctime_nsec(),
            })
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Kind {
        Dir,
        Data,
        Scratch,
        Lock,
        Guard,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Entry {
        identity: Identity,
        kind: Kind,
        digest: Option<blake3::Hash>,
    }

    pub(crate) struct LegacySource {
        workspace: PathBuf,
        workspace_fd: File,
        claude_fd: File,
        root: File,
        workspace_id: Identity,
        claude_id: Identity,
        root_id: Identity,
        mount: Mount,
        entries: BTreeMap<PathBuf, Entry>,
        // Lock existing holders for the entire inspection/copy, without creating source files.
        _locks: Vec<File>,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Mount {
        dev: u64,
        #[cfg(target_os = "linux")]
        id: u64,
        #[cfg(target_os = "macos")]
        mounted_on: [u8; 32],
    }

    fn mount(file: &File) -> Result<Mount> {
        let dev = file.metadata()?.dev();
        #[cfg(target_os = "linux")]
        {
            let mut stat: libc::statx = unsafe { std::mem::zeroed() };
            // SAFETY: empty path and AT_EMPTY_PATH address the held descriptor; stat is writable.
            let rc = unsafe {
                libc::statx(
                    file.as_raw_fd(),
                    c"".as_ptr(),
                    libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
                    libc::STATX_MNT_ID,
                    &mut stat,
                )
            };
            if rc != 0 {
                return Err(io::Error::last_os_error()).context("query source mount identity");
            }
            ensure!(
                stat.stx_mask & libc::STATX_MNT_ID != 0,
                "source mount identity unavailable"
            );
            Ok(Mount {
                dev,
                id: stat.stx_mnt_id,
            })
        }
        #[cfg(target_os = "macos")]
        {
            let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
            // SAFETY: the descriptor is held and stat points to writable storage.
            if unsafe { libc::fstatfs(file.as_raw_fd(), &mut stat) } != 0 {
                return Err(io::Error::last_os_error()).context("query source mount identity");
            }
            let name = unsafe { CStr::from_ptr(stat.f_mntonname.as_ptr()) }.to_bytes();
            Ok(Mount {
                dev,
                mounted_on: *blake3::hash(name).as_bytes(),
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = dev;
            bail!("legacy mount identity is unsupported on this platform")
        }
    }

    fn cstr(name: &OsStr) -> Result<CString> {
        Ok(CString::new(name.as_bytes())?)
    }

    fn open_at(parent: RawFd, name: &OsStr, flags: i32) -> io::Result<File> {
        let name = CString::new(name.as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: valid descriptor and NUL-terminated name; returned fd is owned here.
        let fd = unsafe {
            libc::openat(
                parent,
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { File::from_raw_fd(fd) })
        }
    }

    fn open_dir(parent: &File, name: &OsStr) -> io::Result<File> {
        open_at(parent.as_raw_fd(), name, libc::O_RDONLY | libc::O_DIRECTORY)
    }

    fn create_staged_file(parent: &File, name: &OsStr) -> Result<File> {
        let name = cstr(name)?;
        // SAFETY: exclusive creation below the held private stage.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error()).context("create staging file");
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn safe(file: &File, expected: Mount, directory: bool) -> Result<Identity> {
        let m = file.metadata()?;
        let id = Identity::of(file)?;
        // Group/world writable source objects are not stable against other users.
        ensure!(
            id.uid == unsafe { libc::geteuid() } && id.mode & 0o7022 == 0,
            "legacy object has unsafe ownership or permissions"
        );
        ensure!(
            mount(file)? == expected,
            "legacy object crosses a filesystem mount"
        );
        if directory {
            ensure!(m.is_dir(), "legacy object is not a directory");
        } else {
            ensure!(
                m.is_file() && id.links == 1,
                "legacy object is not a single-link regular file"
            );
        }
        Ok(id)
    }

    fn names(dir: &File) -> Result<Vec<std::ffi::OsString>> {
        // Open a new description so enumeration never changes the held directory's offset.
        let iter = open_dir(dir, OsStr::new("."))?;
        let fd = std::os::fd::IntoRawFd::into_raw_fd(iter);
        // SAFETY: fd is a newly owned directory fd; fdopendir assumes ownership on success.
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            unsafe { libc::close(fd) };
            return Err(io::Error::last_os_error().into());
        }
        struct Dir(*mut libc::DIR);
        impl Drop for Dir {
            fn drop(&mut self) {
                unsafe {
                    libc::closedir(self.0);
                }
            }
        }
        let stream = Dir(stream);
        let mut out = Vec::new();
        loop {
            // errno must be cleared to distinguish end-of-directory from an I/O error.
            #[cfg(any(target_os = "linux", target_os = "android"))]
            unsafe {
                *libc::__errno_location() = 0;
            }
            #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
            unsafe {
                *libc::__error() = 0;
            }
            let ent = unsafe { libc::readdir(stream.0) };
            if ent.is_null() {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(0) {
                    return Err(e.into());
                }
                break;
            }
            let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) }.to_bytes();
            if name != b"." && name != b".." {
                use std::os::unix::ffi::OsStringExt;
                out.push(std::ffi::OsString::from_vec(name.to_vec()));
                ensure!(
                    out.len() <= MAX_ENTRIES,
                    "legacy directory has too many entries"
                );
            }
        }
        out.sort();
        Ok(out)
    }

    fn valid_id(id: &str) -> bool {
        crate::infrastructure::utils::sanitize_id(id).is_ok()
    }
    fn decimal(s: &str) -> bool {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'))
    }
    fn tagged(s: &str) -> bool {
        s.strip_prefix(".rustain-")
            .and_then(|s| s.strip_suffix(".tmp"))
            .and_then(|s| s.split_once('-'))
            .is_some_and(|(p, n)| {
                decimal(p)
                    && decimal(n)
                    && p.parse::<u32>()
                        .is_ok_and(|p| p > 0 && p <= i32::MAX as u32)
                    && n.parse::<u64>().is_ok()
            })
    }

    // Classification is structural only. Record contents are validated separately.
    fn classify(parent: &Path, name: &str, is_dir: bool) -> Result<Kind> {
        let parts: Vec<_> = parent.components().collect();
        let kind = match parts.len() {
            0 if is_dir && (name == ".rustain-authority" || valid_id(name)) => Kind::Dir,
            0 if !is_dir
                && (tagged(name)
                    || name
                        .strip_suffix(".meta.json.tmp")
                        .or_else(|| name.strip_suffix(".session.json.tmp"))
                        .is_some_and(valid_id)) =>
            {
                Kind::Scratch
            }
            0 if !is_dir
                && name
                    .strip_suffix(".meta.json")
                    .or_else(|| name.strip_suffix(".session.json"))
                    .is_some_and(valid_id) =>
            {
                Kind::Data
            }
            1 if parent == Path::new(".rustain-authority") && !is_dir => {
                if tagged(name) {
                    Kind::Scratch
                } else if name
                    .strip_prefix(".scratch-")
                    .and_then(|s| s.strip_suffix(".guard"))
                    .is_some_and(|s| {
                        decimal(s)
                            && s.parse::<u32>()
                                .is_ok_and(|p| p > 0 && p <= i32::MAX as u32)
                    })
                {
                    Kind::Guard
                } else if name.strip_suffix(".lock").is_some_and(valid_id) {
                    Kind::Lock
                } else if name
                    .strip_suffix(".seq")
                    .or_else(|| name.strip_suffix(".auth.json"))
                    .is_some_and(valid_id)
                {
                    Kind::Data
                } else {
                    bail!("unclassified legacy authority entry: {name}")
                }
            }
            1 if is_dir && matches!(name, "images" | "snapshots") => Kind::Dir,
            1 if !is_dir
                && (tagged(name)
                    || matches!(
                        name,
                        "conversation.json.tmp"
                            | "meta.json.tmp"
                            | "checkpoints.json.tmp"
                            | "rewind_txn.json.tmp"
                    )) =>
            {
                Kind::Scratch
            }
            1 if !is_dir
                && matches!(
                    name,
                    "conversation.json" | "meta.json" | "checkpoints.json" | "rewind_txn.json"
                ) =>
            {
                Kind::Data
            }
            2 if !is_dir
                && parent.file_name() == Some(OsStr::new("snapshots"))
                && (tagged(name)
                    || name
                        .strip_suffix(".tmp")
                        .and_then(|s| s.split_once('_'))
                        .is_some_and(|(id, hash)| {
                            decimal(id)
                                && id.parse::<u64>().is_ok()
                                && hash.len() == 16
                                && hash
                                    .bytes()
                                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                        })) =>
            {
                Kind::Scratch
            }
            2 if !is_dir
                && matches!(
                    parent.file_name().and_then(OsStr::to_str),
                    Some("images" | "snapshots")
                )
                && !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) =>
            {
                Kind::Data
            }
            _ => bail!("unclassified legacy entry: {}", parent.join(name).display()),
        };
        Ok(kind)
    }

    fn digest(file: &mut File, size: u64) -> Result<blake3::Hash> {
        let mut hash = blake3::Hasher::new();
        let mut buf = [0u8; 64 * 1024];
        let mut count = 0u64;
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            count += n as u64;
            ensure!(count <= size, "legacy file changed while reading");
            hash.update(&buf[..n]);
        }
        ensure!(count == size, "legacy file changed while reading");
        Ok(hash.finalize())
    }

    fn scan(
        dir: &File,
        relative: &Path,
        expected: Mount,
        entries: &mut BTreeMap<PathBuf, Entry>,
        total: &mut u64,
        locks: &mut Option<Vec<File>>,
    ) -> Result<()> {
        for name in names(dir)? {
            let name_str = name.to_str().context("non-UTF-8 legacy entry name")?;
            let path = relative.join(&name);
            // O_NONBLOCK prevents a special file from blocking before its type is checked.
            let mut file = open_at(dir.as_raw_fd(), &name, libc::O_RDONLY | libc::O_NONBLOCK)
                .with_context(|| format!("open legacy entry {}", path.display()))?;
            let is_dir = file.metadata()?.is_dir();
            let kind = classify(relative, name_str, is_dir)?;
            let identity = safe(&file, expected, is_dir)
                .with_context(|| format!("unsafe legacy entry {}", path.display()))?;
            ensure!(
                entries.len() < MAX_ENTRIES,
                "legacy tree has too many entries"
            );
            let hash = if is_dir {
                None
            } else {
                ensure!(
                    identity.size <= MAX_FILE,
                    "legacy file too large: {}",
                    path.display()
                );
                *total = total
                    .checked_add(identity.size)
                    .context("legacy byte count overflow")?;
                ensure!(*total <= MAX_TOTAL, "legacy tree is too large");
                if matches!(kind, Kind::Lock | Kind::Guard)
                    && let Some(held) = locks.as_mut()
                {
                    // SAFETY: flock acts on this held descriptor; nonblocking detects known holders.
                    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0
                    {
                        bail!("legacy lock is busy: {}", path.display());
                    }
                    held.push(file.try_clone()?);
                }
                Some(digest(&mut file, identity.size)?)
            };
            ensure!(
                Identity::of(&file)? == identity,
                "legacy entry changed: {}",
                path.display()
            );
            entries.insert(
                path.clone(),
                Entry {
                    identity,
                    kind,
                    digest: hash,
                },
            );
            if is_dir {
                scan(&file, &path, expected, entries, total, locks)?;
            }
        }
        Ok(())
    }

    impl LegacySource {
        pub(crate) fn inspect(workspace: &Path) -> Result<Option<Self>> {
            ensure!(
                workspace.is_absolute(),
                "workspace must be canonical and absolute"
            );
            let path = cstr(workspace.as_os_str())?;
            // SAFETY: the canonical path is NUL-terminated; descriptor ownership transfers to File.
            let fd = unsafe {
                libc::open(
                    path.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error()).context("open workspace");
            }
            let workspace_fd = unsafe { File::from_raw_fd(fd) };
            let workspace_id = Identity::of(&workspace_fd)?;
            let mount = mount(&workspace_fd)?;
            let claude_fd = match open_dir(&workspace_fd, OsStr::new(".claude")) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e).context("open legacy .claude"),
            };
            let claude_id = safe(&claude_fd, mount, true).context("unsafe legacy .claude")?;
            let root = match open_dir(&claude_fd, OsStr::new("sessions")) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e).context("open legacy sessions"),
            };
            let root_id = safe(&root, mount, true).context("unsafe legacy sessions")?;
            let mut entries = BTreeMap::new();
            let mut locks = Some(Vec::new());
            scan(
                &root,
                Path::new(""),
                mount,
                &mut entries,
                &mut 0,
                &mut locks,
            )?;
            let source = Self {
                workspace: workspace.to_owned(),
                workspace_fd,
                claude_fd,
                root,
                workspace_id,
                claude_id,
                root_id,
                mount,
                entries,
                _locks: locks.unwrap_or_default(),
            };
            source.recheck()?;
            if source.entries.iter().all(|(p, e)| {
                matches!(e.kind, Kind::Scratch | Kind::Lock | Kind::Guard)
                    || (p == Path::new(".rustain-authority") && e.kind == Kind::Dir)
            }) {
                Ok(None)
            } else {
                Ok(Some(source))
            }
        }

        pub(crate) fn recheck(&self) -> Result<()> {
            let workspace = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&self.workspace)
                .context("reopen workspace")?;
            ensure!(
                Identity::of(&workspace)? == self.workspace_id
                    && Identity::of(&self.workspace_fd)? == self.workspace_id,
                "workspace changed during legacy inspection"
            );
            let claude = open_dir(&self.workspace_fd, OsStr::new(".claude"))?;
            let root = open_dir(&self.claude_fd, OsStr::new("sessions"))?;
            ensure!(
                Identity::of(&claude)? == self.claude_id
                    && Identity::of(&self.claude_fd)? == self.claude_id
                    && Identity::of(&root)? == self.root_id
                    && Identity::of(&self.root)? == self.root_id,
                "legacy source ancestors changed"
            );
            let mut current = BTreeMap::new();
            scan(
                &self.root,
                Path::new(""),
                self.mount,
                &mut current,
                &mut 0,
                &mut None,
            )?;
            ensure!(
                current == self.entries,
                "legacy source membership or content changed"
            );
            Ok(())
        }

        pub(crate) fn copy_and_verify(&self, staging_path: &Path) -> Result<()> {
            self.recheck()?;
            let staging = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(staging_path)
                .context("open private staging sessions")?;
            let stage_id = Identity::of(&staging)?;
            ensure!(
                staging.metadata()?.is_dir()
                    && stage_id.uid == unsafe { libc::geteuid() }
                    && stage_id.mode & 0o077 == 0,
                "staging sessions directory is not private"
            );
            ensure!(
                names(&staging)?.is_empty(),
                "staging sessions directory is not empty"
            );
            for (path, entry) in &self.entries {
                if matches!(entry.kind, Kind::Scratch | Kind::Guard) {
                    continue;
                }
                let mut src_parent = self.root.try_clone()?;
                let mut dst_parent = staging.try_clone()?;
                if let Some(parent) = path.parent() {
                    for part in parent.components() {
                        src_parent = open_dir(&src_parent, part.as_os_str())?;
                        dst_parent = open_dir(&dst_parent, part.as_os_str())?;
                    }
                }
                let name = path.file_name().context("legacy entry without name")?;
                if entry.kind == Kind::Dir {
                    let n = cstr(name)?;
                    // SAFETY: name is one component under the held staging directory.
                    if unsafe { libc::mkdirat(dst_parent.as_raw_fd(), n.as_ptr(), 0o700) } != 0 {
                        return Err(io::Error::last_os_error()).context("create staging directory");
                    }
                    continue;
                }
                let mut src = open_at(
                    src_parent.as_raw_fd(),
                    name,
                    libc::O_RDONLY | libc::O_NONBLOCK,
                )?;
                ensure!(
                    Identity::of(&src)? == entry.identity && mount(&src)? == self.mount,
                    "legacy entry changed: {}",
                    path.display()
                );
                let mut dst = create_staged_file(&dst_parent, name)?;
                if entry.kind != Kind::Lock {
                    let mut h = blake3::Hasher::new();
                    let mut count = 0u64;
                    let mut buf = [0u8; 64 * 1024];
                    loop {
                        let n = src.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        count += n as u64;
                        ensure!(
                            count <= entry.identity.size,
                            "legacy file grew: {}",
                            path.display()
                        );
                        h.update(&buf[..n]);
                        dst.write_all(&buf[..n])?;
                    }
                    ensure!(
                        count == entry.identity.size
                            && Some(h.finalize()) == entry.digest
                            && Identity::of(&src)? == entry.identity,
                        "legacy file changed: {}",
                        path.display()
                    );
                    drop(dst);
                    let mut copied = open_at(dst_parent.as_raw_fd(), name, libc::O_RDONLY)?;
                    ensure!(
                        digest(&mut copied, count)? == entry.digest.unwrap(),
                        "staged file differs: {}",
                        path.display()
                    );
                }
            }
            // Directory restore never reads the flat sidecar. Preserve a verified
            // flat-only sidecar in the effective layout of a mixed legacy store.
            for (path, entry) in &self.entries {
                let Some(id) = path
                    .to_str()
                    .and_then(|name| name.strip_suffix(".session.json"))
                    .filter(|_| path.components().count() == 1 && entry.kind == Kind::Data)
                else {
                    continue;
                };
                let dir = Path::new(id);
                if !self.entries.contains_key(&dir.join("conversation.json"))
                    || self.entries.contains_key(&dir.join("meta.json"))
                {
                    continue;
                }
                let target = open_dir(&staging, dir.as_os_str())?;
                let source = open_at(staging.as_raw_fd(), path.as_os_str(), libc::O_RDONLY)?;
                let mut output = create_staged_file(&target, OsStr::new("meta.json"))?;
                let count = io::copy(&mut source.take(entry.identity.size), &mut output)?;
                drop(output);
                let mut copied =
                    open_at(target.as_raw_fd(), OsStr::new("meta.json"), libc::O_RDONLY)?;
                ensure!(
                    count == entry.identity.size
                        && Some(digest(&mut copied, count)?) == entry.digest,
                    "staged metadata differs: {}",
                    path.display()
                );
            }
            // An authority may survive without its old lock inode. Never copy lock
            // contents or ownership; each imported authority gets a fresh lock file.
            for path in self.entries.keys() {
                if path.parent() != Some(Path::new(".rustain-authority")) {
                    continue;
                }
                let Some(id) = path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .and_then(|s| s.strip_suffix(".auth.json"))
                else {
                    continue;
                };
                let lock_name = format!("{id}.lock");
                if self
                    .entries
                    .contains_key(&Path::new(".rustain-authority").join(&lock_name))
                {
                    continue;
                }
                let dir = open_dir(&staging, OsStr::new(".rustain-authority"))?;
                let name = cstr(OsStr::new(&lock_name))?;
                // SAFETY: exclusive creation under the private held authority directory.
                let fd = unsafe {
                    libc::openat(
                        dir.as_raw_fd(),
                        name.as_ptr(),
                        libc::O_WRONLY
                            | libc::O_CREAT
                            | libc::O_EXCL
                            | libc::O_NOFOLLOW
                            | libc::O_CLOEXEC,
                        0o600,
                    )
                };
                if fd < 0 {
                    return Err(io::Error::last_os_error())
                        .context("create staging authority lock");
                }
                drop(unsafe { File::from_raw_fd(fd) });
            }
            self.recheck()?;
            let named = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(staging_path)
                .context("reopen private staging sessions")?;
            let named_id = Identity::of(&named)?;
            ensure!(
                named_id.dev == stage_id.dev && named_id.ino == stage_id.ino,
                "staging sessions directory changed"
            );
            crate::adapters::filesystem::validate_legacy_staging(staging_path, &self.workspace)?;
            let named = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(staging_path)
                .context("reopen validated staging sessions")?;
            let named_id = Identity::of(&named)?;
            ensure!(
                named_id.dev == stage_id.dev && named_id.ino == stage_id.ino,
                "staging sessions directory changed"
            );
            self.recheck()?;
            Ok(())
        }
    }
}

#[cfg(unix)]
pub(super) use unix::LegacySource;

#[cfg(not(unix))]
pub(super) struct LegacySource;
#[cfg(not(unix))]
impl LegacySource {
    pub(super) fn inspect(_workspace: &Path) -> anyhow::Result<Option<Self>> {
        anyhow::bail!("offline legacy inspection is unsupported on this platform")
    }
    pub(super) fn copy_and_verify(&self, _staging: &Path) -> anyhow::Result<()> {
        anyhow::bail!("offline legacy inspection is unsupported on this platform")
    }
}
