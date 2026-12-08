//! The protected grant store (ADR-23-11-01 A2 / R2-03, A5 / R2-08).
//!
//! A private subtree separate from sessions, checkpoints, traces and provider
//! credentials: `grants/` (one record per authority key), `staging/` (the only
//! place a record is written before the atomic rename), `lease/` (one lock file
//! per key). Opening a store needs an [`ExclusionProof`], so no grant, pending
//! record or staging file can exist unless tool and stdio children were shown to
//! be unable to read the subtree. Writes are compare-and-replace under a
//! cross-process lease: no unconditional write exists, even for first creation.

use std::ffi::CString;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroize;

use super::fsx::{self, Last};
use super::{ExclusionProof, Refusal};

const MAX_RECORD_BYTES: u64 = 64 * 1024;
pub(crate) const LEASE_WAIT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GrantStatus {
    /// Usable: a bound access token and (when qualified) a refresh token.
    Active,
    /// A refresh was sent (or may have been) and its outcome is not committed.
    Pending,
    /// The issuer definitively refused the unchanged refresh token.
    Refused,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Grant {
    pub(crate) version: u32,
    pub(crate) key: String,
    pub(crate) generation: u64,
    pub(crate) status: GrantStatus,
    pub(crate) access_token: String,
    pub(crate) expires_at: u64,
    pub(crate) refresh_token: Option<String>,
    /// SHA-256 of the refresh token a pending refresh spent.
    pub(crate) pending_spent: Option<String>,
    pub(crate) scope: String,
    /// The authority revision this record was issued and last committed under.
    #[serde(default)]
    pub(crate) authority: String,
}

impl std::fmt::Debug for Grant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Grant")
            .field("generation", &self.generation)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.access_token.zeroize();
        if let Some(token) = &mut self.refresh_token {
            token.zeroize();
        }
    }
}

pub(crate) fn sha256_hex(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
        hasher.update([0u8]);
    }
    hex(&hasher.finalize())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// The stable authority key a grant is stored under.
pub(crate) fn authority_key(
    server_id: &str,
    resource: &str,
    issuer: &str,
    client_id: &str,
    scopes: &[String],
) -> String {
    let mut scopes: Vec<&str> = scopes.iter().map(String::as_str).collect();
    scopes.sort_unstable();
    let joined = scopes.join(" ");
    sha256_hex(&[
        b"rustain-mcp-oauth-grant-v1",
        server_id.as_bytes(),
        resource.as_bytes(),
        issuer.as_bytes(),
        client_id.as_bytes(),
        joined.as_bytes(),
    ])[..32]
        .to_owned()
}

fn valid_key(key: &str) -> bool {
    key.len() == 32
        && key
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// A held cross-process lock on one authority key.
pub(crate) struct Lease {
    key: String,
    _file: File,
}

impl Lease {
    pub(crate) fn key(&self) -> &str {
        &self.key
    }
}

pub(crate) struct Store {
    root: PathBuf,
    grants: File,
    staging: File,
    lease: File,
}

fn c_name(name: &str) -> Result<CString, Refusal> {
    CString::new(name).map_err(|_| Refusal::Storage)
}

impl Store {
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Open the store, creating the private subtree when `create` is set.
    pub(crate) fn open(
        root: &Path,
        _proof: &ExclusionProof,
        create: bool,
    ) -> Result<Option<Self>, Refusal> {
        if create && fsx::walk(root, Some(root), Last::PrivateDir)?.is_none() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root)
                .map_err(|_| Refusal::Storage)?;
        }
        if fsx::walk(root, Some(root), Last::PrivateDir)?.is_none() {
            return Ok(None);
        }
        let mut dirs = Vec::with_capacity(3);
        for name in ["grants", "staging", "lease"] {
            let path = root.join(name);
            if fsx::walk(&path, Some(root), Last::PrivateDir)?.is_none() {
                if !create {
                    return Ok(None);
                }
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .map_err(|_| Refusal::Storage)?;
            }
            dirs.push(fsx::walk(&path, Some(root), Last::PrivateDir)?.ok_or(Refusal::Storage)?);
        }
        let lease = dirs.pop().ok_or(Refusal::Storage)?;
        let staging = dirs.pop().ok_or(Refusal::Storage)?;
        let grants = dirs.pop().ok_or(Refusal::Storage)?;
        Ok(Some(Self {
            root: root.to_owned(),
            grants,
            staging,
            lease,
        }))
    }

    /// Read a record. A malformed, mislabeled or oversized record is refused,
    /// never treated as absent: absence would let a first-creation write win.
    pub(crate) fn read(&self, key: &str) -> Result<Option<Grant>, Refusal> {
        if !valid_key(key) {
            return Err(Refusal::Storage);
        }
        let name = c_name(&format!("{key}.json"))?;
        // SAFETY: held directory descriptor and NUL-terminated name.
        let fd = unsafe {
            libc::openat(
                self.grants.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            return if error.kind() == std::io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(Refusal::Storage)
            };
        }
        // SAFETY: fresh descriptor owned here.
        let file = unsafe { File::from_raw_fd(fd) };
        {
            use std::os::unix::fs::MetadataExt;
            let meta = file.metadata().map_err(|_| Refusal::Storage)?;
            // SAFETY: geteuid has no preconditions.
            let uid = unsafe { libc::geteuid() };
            if !(meta.is_file()
                && meta.nlink() == 1
                && meta.uid() == uid
                && meta.mode() & 0o077 == 0)
            {
                return Err(Refusal::Storage);
            }
        }
        let bytes = fsx::read_held(file, MAX_RECORD_BYTES)?;
        let grant: Grant = serde_json::from_slice(&bytes).map_err(|_| Refusal::Storage)?;
        if grant.version != 1 || grant.key != key {
            return Err(Refusal::Storage);
        }
        Ok(Some(grant))
    }

    /// Take the cross-process lease for `key`, waiting up to `timeout`.
    pub(crate) async fn lease(&self, key: &str, timeout: Duration) -> Result<Lease, Refusal> {
        if !valid_key(key) {
            return Err(Refusal::Storage);
        }
        let name = c_name(&format!("{key}.lock"))?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // SAFETY: held directory descriptor and NUL-terminated name.
            let fd = unsafe {
                libc::openat(
                    self.lease.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                    0o600 as libc::c_uint,
                )
            };
            if fd < 0 {
                return Err(Refusal::Storage);
            }
            // SAFETY: fresh descriptor owned here.
            let file = unsafe { File::from_raw_fd(fd) };
            // SAFETY: valid descriptor.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Lease {
                    key: key.to_owned(),
                    _file: file,
                });
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Refusal::Busy);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Durably compare-and-replace the record for `lease`'s key. `expected` is
    /// the generation the caller read (`None` for expected absence); the new
    /// record must be exactly one generation later.
    pub(crate) fn cas(
        &self,
        lease: &Lease,
        expected: Option<u64>,
        mut new: Grant,
    ) -> Result<(), Refusal> {
        if new.key != lease.key() || new.version != 1 {
            return Err(Refusal::Storage);
        }
        let current = self.read(lease.key())?.map(|grant| grant.generation);
        if current != expected {
            return Err(Refusal::Conflict);
        }
        new.generation = expected.unwrap_or(0) + 1;
        let bytes = serde_json::to_vec(&new).map_err(|_| Refusal::Storage)?;
        let staged = format!("{}.{}.tmp", lease.key(), std::process::id());
        let staged_c = c_name(&staged)?;
        // SAFETY: held directory descriptor and NUL-terminated name.
        let fd = unsafe {
            libc::openat(
                self.staging.as_raw_fd(),
                staged_c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(Refusal::Storage);
        }
        // SAFETY: fresh descriptor owned here.
        let mut file = unsafe { File::from_raw_fd(fd) };
        let unlink = || {
            // SAFETY: held directory descriptor and NUL-terminated name.
            unsafe { libc::unlinkat(self.staging.as_raw_fd(), staged_c.as_ptr(), 0) };
        };
        if file.write_all(&bytes).is_err() || file.sync_all().is_err() {
            unlink();
            return Err(Refusal::Storage);
        }
        drop(file);
        let target = c_name(&format!("{}.json", lease.key()))?;
        // SAFETY: both descriptors are held directories; names are NUL-terminated.
        let renamed = unsafe {
            libc::renameat(
                self.staging.as_raw_fd(),
                staged_c.as_ptr(),
                self.grants.as_raw_fd(),
                target.as_ptr(),
            )
        };
        if renamed != 0 {
            unlink();
            return Err(Refusal::Storage);
        }
        // SAFETY: valid directory descriptor.
        if unsafe { libc::fsync(self.grants.as_raw_fd()) } != 0 {
            return Err(Refusal::Storage);
        }
        new.zeroize_tokens();
        Ok(())
    }
}

impl Grant {
    fn zeroize_tokens(&mut self) {
        self.access_token.zeroize();
        if let Some(token) = &mut self.refresh_token {
            token.zeroize();
        }
    }

    pub(crate) fn new(key: &str, status: GrantStatus) -> Self {
        Self {
            version: 1,
            key: key.to_owned(),
            generation: 0,
            status,
            access_token: String::new(),
            expires_at: 0,
            refresh_token: None,
            pending_spent: None,
            scope: String::new(),
            authority: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proof() -> ExclusionProof {
        ExclusionProof::for_tests()
    }

    fn open(dir: &Path) -> Store {
        Store::open(&dir.join("mcp-oauth"), &proof(), true)
            .expect("open")
            .expect("created")
    }

    fn grant(key: &str, token: &str) -> Grant {
        let mut grant = Grant::new(key, GrantStatus::Active);
        grant.access_token = token.into();
        grant.refresh_token = Some("r".into());
        grant
    }

    #[tokio::test]
    async fn first_creation_and_replacement_are_compare_and_replace() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let key = authority_key(
            "s",
            "https://127.0.0.1:1/mcp",
            "https://127.0.0.1:2",
            "c",
            &[],
        );
        assert!(store.read(&key).unwrap().is_none());
        let lease = store.lease(&key, LEASE_WAIT).await.unwrap();
        store.cas(&lease, None, grant(&key, "a1")).unwrap();
        // A second "first creation" loses.
        assert_eq!(
            store.cas(&lease, None, grant(&key, "a2")).unwrap_err(),
            Refusal::Conflict
        );
        let read = store.read(&key).unwrap().unwrap();
        assert_eq!((read.generation, read.access_token.as_str()), (1, "a1"));
        store.cas(&lease, Some(1), grant(&key, "a3")).unwrap();
        assert_eq!(store.read(&key).unwrap().unwrap().generation, 2);
        // A stale expectation loses and leaves the winner intact.
        assert_eq!(
            store.cas(&lease, Some(1), grant(&key, "a4")).unwrap_err(),
            Refusal::Conflict
        );
        assert_eq!(store.read(&key).unwrap().unwrap().access_token, "a3");
    }

    #[tokio::test]
    async fn the_lease_excludes_a_second_holder_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let key = authority_key("s", "r", "i", "c", &[]);
        let first = store.lease(&key, LEASE_WAIT).await.unwrap();
        assert_eq!(
            store.lease(&key, Duration::from_millis(80)).await.err(),
            Some(Refusal::Busy)
        );
        drop(first);
        assert!(store.lease(&key, Duration::from_millis(80)).await.is_ok());
    }

    #[test]
    fn records_and_directories_are_private_and_symlinks_are_refused() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let root = dir.path().join("mcp-oauth");
        for sub in ["", "grants", "staging", "lease"] {
            let mode = std::fs::metadata(root.join(sub)).unwrap().mode();
            assert_eq!(mode & 0o077, 0, "{sub} is private");
        }
        drop(store);
        // Replacing a subdirectory by a link is refused at the next open.
        let real = dir.path().join("elsewhere");
        std::fs::create_dir(&real).unwrap();
        std::fs::remove_dir_all(root.join("grants")).unwrap();
        symlink(&real, root.join("grants")).unwrap();
        assert!(Store::open(&root, &proof(), false).is_err());
    }

    #[tokio::test]
    async fn a_world_readable_or_mislabeled_record_is_refused_not_absent() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let key = authority_key("s", "r", "i", "c", &[]);
        let lease = store.lease(&key, LEASE_WAIT).await.unwrap();
        store.cas(&lease, None, grant(&key, "a1")).unwrap();
        let path = dir
            .path()
            .join("mcp-oauth/grants")
            .join(format!("{key}.json"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.read(&key).is_err());
    }

    #[test]
    fn debug_output_never_carries_a_token() {
        let mut g = Grant::new(&"a".repeat(32), GrantStatus::Active);
        g.access_token = "SECRET-ACCESS".into();
        g.refresh_token = Some("SECRET-REFRESH".into());
        let text = format!("{g:?}");
        assert!(!text.contains("SECRET"), "{text}");
    }
}
