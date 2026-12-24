//! The stable local scope of a workspace (Story 27.1, ADR-27-1-01 Amendment 1 point 1,
//! ADR-27-1-02 §5).
//!
//! A scope is a random 128-bit ID, one per workspace, kept in the conversation namespace
//! of the data directory: `<conversation root>/scopes/<key>`, where the key is the full
//! blake3 hash of the canonical workspace path's raw OS bytes. It names the workspace's
//! sender record (`<conversation root>/<scope>/`) and is the principal a local session
//! sends as. It survives restarts. Moving the workspace or deleting the record makes a new
//! scope; an unreadable, unsafe or malformed record is refused, never replaced or repaired.
//!
//! Every directory of the namespace is opened without following a link and judged on the
//! descriptor (a directory, this account's, exactly 0700) before anything is read or written
//! below it. Every name this module creates is made durable before it returns: the scope
//! file is synced, then `scopes/` (also when the record already existed, because its creator
//! may have crashed before its own sync), then the conversation root, which holds the names
//! `scopes` and `<scope>`, then the root's parent, which holds the root's own name.

use std::path::{Path, PathBuf};

use crate::domain::models::conversation_delivery::{LocalPrincipal, SESSION_PRINCIPAL_PREFIX};

#[cfg(unix)]
const SCOPES_DIR: &str = "scopes";
const ID_BYTES: usize = 16;

/// A workspace's random, stable scope ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionScope([u8; ID_BYTES]);

/// Why a scope cannot be opened. Nothing here is retried or repaired.
#[derive(Debug, thiserror::Error)]
pub enum ScopeError {
    #[error("the workspace path cannot be canonicalized: {0}")]
    Workspace(#[source] std::io::Error),
    #[error("the scope record cannot be accessed: {0}")]
    Io(#[source] std::io::Error),
    #[error("the scope record is not safe to use: {0}")]
    Unsafe(&'static str),
    #[error("the scope record is not 32 lowercase hexadecimal digits")]
    Malformed,
    #[error("scopes need a Unix host")]
    Unsupported,
}

impl SessionScope {
    /// The scope of `workspace`, created on first use. Racing processes all end with the
    /// one ID that won the creation, and no reader ever sees a partial record.
    pub fn open(conversation_root: &Path, workspace: &Path) -> Result<Self, ScopeError> {
        let canonical = workspace.canonicalize().map_err(ScopeError::Workspace)?;
        let key = blake3::hash(canonical.as_os_str().as_encoded_bytes()).to_hex();
        record::load_or_create(conversation_root, key.as_str()).map(Self)
    }

    /// The ID as 32 lowercase hexadecimal digits.
    #[must_use]
    pub fn hex(&self) -> String {
        hex::encode(self.0)
    }

    /// The principal a local session of this workspace sends as.
    #[must_use]
    pub fn principal(&self) -> LocalPrincipal {
        // `session-` plus 32 hexadecimal digits is 40 bytes of the identifier alphabet.
        LocalPrincipal::parse(format!("{SESSION_PRINCIPAL_PREFIX}{}", self.hex()))
            .expect("a scope principal is always a valid identifier")
    }

    /// This scope's private record directory under the conversation root. It is created
    /// 0700; one that exists must already be a directory of this account, exactly 0700, and
    /// not a link, or it is refused and left as it is. Its name is made durable in the root.
    pub fn record_dir(&self, conversation_root: &Path) -> Result<PathBuf, ScopeError> {
        let dir = conversation_root.join(self.hex());
        record::private_dir(&dir)?;
        sync_dir(conversation_root).map_err(ScopeError::Io)?;
        Ok(dir)
    }
}

/// Make the names in directory `path` durable. Every sync of the conversation namespace goes
/// through here, so that what is synced, and when, is read in one place.
pub(crate) fn sync_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(unix)]
mod record {
    use std::fs::{DirBuilder, File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    use rand_core::{OsRng, RngCore};

    use super::{ID_BYTES, ScopeError, sync_dir};

    /// Create `path` 0700 if it is missing, then open it without following a link and judge
    /// the descriptor. An existing directory is never repaired.
    pub(super) fn private_dir(path: &Path) -> Result<(), ScopeError> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(ScopeError::Io)?;
        let held = open_no_follow(path, libc::O_DIRECTORY)?
            .ok_or(ScopeError::Unsafe("its directory vanished"))?;
        let meta = held.metadata().map_err(ScopeError::Io)?;
        judge(
            &meta,
            meta.is_dir(),
            "its directory is not a directory",
            0o700,
        )
    }

    /// The record's owner, kind and mode are judged on the opened descriptor.
    fn judge(
        meta: &std::fs::Metadata,
        kind_ok: bool,
        what: &'static str,
        mode: u32,
    ) -> Result<(), ScopeError> {
        if !kind_ok {
            return Err(ScopeError::Unsafe(what));
        }
        // SAFETY: geteuid has no preconditions.
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(ScopeError::Unsafe("it is not owned by this account"));
        }
        if meta.mode() & 0o7777 != mode {
            return Err(ScopeError::Unsafe("its mode is not owner-only"));
        }
        Ok(())
    }

    fn open_no_follow(path: &Path, flags: i32) -> Result<Option<File>, ScopeError> {
        match OpenOptions::new()
            .read(true)
            .custom_flags(flags | libc::O_NOFOLLOW)
            .open(path)
        {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                Err(ScopeError::Unsafe("it is a link"))
            }
            Err(error) => Err(ScopeError::Io(error)),
        }
    }

    pub(super) fn load_or_create(root: &Path, key: &str) -> Result<[u8; ID_BYTES], ScopeError> {
        let dir = root.join(super::SCOPES_DIR);
        private_dir(&dir)?;
        // The root holds the name `scopes`, and its parent the root's own.
        sync_dir(root).map_err(ScopeError::Io)?;
        if let Some(parent) = root.parent().filter(|p| !p.as_os_str().is_empty()) {
            sync_dir(parent).map_err(ScopeError::Io)?;
        }
        let path = dir.join(key);
        let id = match read(&path)? {
            Some(id) => id,
            None => {
                create(&dir, &path)?;
                read(&path)?.ok_or(ScopeError::Unsafe("it vanished after its creation"))?
            }
        };
        // Also when the record already existed: its creator may have crashed before it synced.
        sync_dir(&dir).map_err(ScopeError::Io)?;
        Ok(id)
    }

    fn read(path: &Path) -> Result<Option<[u8; ID_BYTES]>, ScopeError> {
        // Non-blocking, so a FIFO planted at the path cannot stall the open before the
        // regular-file check below.
        let Some(mut file) = open_no_follow(path, libc::O_NONBLOCK)? else {
            return Ok(None);
        };
        let meta = file.metadata().map_err(ScopeError::Io)?;
        judge(&meta, meta.is_file(), "it is not a regular file", 0o600)?;
        let mut text = Vec::with_capacity(ID_BYTES * 2 + 1);
        (&mut file)
            .take(ID_BYTES as u64 * 2 + 1)
            .read_to_end(&mut text)
            .map_err(ScopeError::Io)?;
        let lowercase_hex = text.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        let mut id = [0u8; ID_BYTES];
        if text.len() != ID_BYTES * 2
            || !lowercase_hex
            || hex::decode_to_slice(&text, &mut id).is_err()
        {
            return Err(ScopeError::Malformed);
        }
        Ok(Some(id))
    }

    /// Write a complete, synced temporary file, then link it to the final name: the link
    /// never replaces an existing record, and the name appears only with its content.
    fn create(dir: &Path, path: &Path) -> Result<(), ScopeError> {
        let mut id = [0u8; ID_BYTES];
        let mut nonce = [0u8; 8];
        OsRng.fill_bytes(&mut id);
        OsRng.fill_bytes(&mut nonce);
        let temporary = dir.join(format!(".tmp-{}", hex::encode(nonce)));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temporary)
            .map_err(ScopeError::Io)?;
        let written = file
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .and_then(|()| file.write_all(hex::encode(id).as_bytes()))
            .and_then(|()| file.sync_all());
        let linked = written.and_then(|()| std::fs::hard_link(&temporary, path));
        // A temporary that cannot be removed is harmless: nothing reads it.
        let _ = std::fs::remove_file(&temporary);
        match linked {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(ScopeError::Io(error)),
        }
        Ok(())
    }
}

#[cfg(not(unix))]
mod record {
    use std::path::Path;

    use super::{ID_BYTES, ScopeError};

    pub(super) fn private_dir(_: &Path) -> Result<(), ScopeError> {
        Err(ScopeError::Unsupported)
    }

    pub(super) fn load_or_create(_: &Path, _: &str) -> Result<[u8; ID_BYTES], ScopeError> {
        Err(ScopeError::Unsupported)
    }
}

#[cfg(all(test, unix))]
mod tests;
