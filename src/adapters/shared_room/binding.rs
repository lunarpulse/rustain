//! The session binding (AD-2808) and the locks that serialise it.
//!
//! A member is one session bound to one room. The binding lives in the room's own `local.json`
//! (AD-2812) and appears together with the room: the store stages a complete room directory and
//! renames it into place, so there is no moment with a room and no binding or the reverse. A
//! session is bound when exactly one room directory names it; finding out takes the data
//! directory's binding lock, so two creators of one session (threads or processes) are
//! serialised and the second one sees the first one's room.

use std::os::fd::AsRawFd as _;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::object::RoomId;
use super::store::{ROOMS_DIR, StoreError, check_dir_opt, io, judge, open_private, read_private};

pub(super) const LOCAL_FILE: &str = "local.json";
pub(super) const BINDING_LOCK: &str = ".bindings.lock";
/// A bound session identifier is one short line.
const MAX_SESSION_BYTES: usize = 256;
const MAX_LOCAL_BYTES: u64 = 4 * 1024;
/// A lock is held for file operations only, never across the network; a longer wait means
/// another owner is wedged and the caller is told so instead of waiting for ever.
const LOCK_PATIENCE: Duration = Duration::from_secs(5);
const LOCK_POLL: Duration = Duration::from_millis(2);

/// An exclusive advisory lock, released when dropped.
#[derive(Debug)]
pub(super) struct LockGuard {
    _held: std::fs::File,
}

/// Take the exclusive lock on `path` (created `0600` when missing), waiting at most
/// [`LOCK_PATIENCE`]. `flock` belongs to the open file description, so two threads of one
/// process exclude each other exactly as two processes do.
pub(super) fn lock(path: &Path) -> Result<LockGuard, StoreError> {
    let file = open_private(path, true, true)?;
    let give_up = Instant::now() + LOCK_PATIENCE;
    loop {
        // SAFETY: `file` owns a valid descriptor for the whole call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(LockGuard { _held: file });
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock {
            return Err(StoreError::Io {
                op: "locking a room file",
                source: error,
            });
        }
        if Instant::now() >= give_up {
            return Err(StoreError::Busy(path.to_owned()));
        }
        std::thread::sleep(LOCK_POLL);
    }
}

/// The host-local state of one room: which session is its member and at which version.
/// Later stories add fields; unknown ones are refused until then.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LocalState {
    pub session: String,
    pub version: u16,
    /// This host's own switch for the approval fallback in this room (Story 28.5). Missing is
    /// off; a rebind or a release always writes it off. The fallback is in force only when this
    /// and the signed setting of the room agree.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fallback: bool,
}

/// A session identifier is a short, nonempty line.
pub(super) fn check_session(session: &str) -> Result<(), StoreError> {
    if session.is_empty()
        || session.len() > MAX_SESSION_BYTES
        || session.chars().any(char::is_control)
    {
        return Err(StoreError::BadSession);
    }
    Ok(())
}

pub(super) fn read_local(room_dir: &Path) -> Result<LocalState, StoreError> {
    let bytes = read_private(&room_dir.join(LOCAL_FILE), MAX_LOCAL_BYTES)?;
    let state: LocalState = serde_json::from_slice(&bytes).map_err(|_| StoreError::Corrupt {
        file: LOCAL_FILE.to_owned(),
        line: 0,
        reason: "not a local state file".to_owned(),
    })?;
    check_session(&state.session).map_err(|_| StoreError::Corrupt {
        file: LOCAL_FILE.to_owned(),
        line: 0,
        reason: "the bound session is not a valid identifier".to_owned(),
    })?;
    Ok(state)
}

/// The room whose directory names `session`, if any. An unreadable room fails the question
/// closed: it cannot be shown that `session` is unbound.
pub(super) fn scan(rooms_dir: &Path, session: &str) -> Result<Option<RoomId>, StoreError> {
    for entry in std::fs::read_dir(rooms_dir).map_err(io("listing the rooms"))? {
        let entry = entry.map_err(io("listing the rooms"))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Ok(room) = RoomId::parse(&name) else {
            continue;
        };
        let path = entry.path();
        let meta = entry.metadata().map_err(io("reading a room directory"))?;
        judge(&path, &meta, true)?;
        if read_local(&path)?.session == session {
            return Ok(Some(room));
        }
    }
    Ok(None)
}

/// Like [`scan`], for a host that answers it on every provider request. `known` holds, per
/// room, the session last read from it. A room that cannot be read now fails the question
/// only for a session that may be bound to it: the one `known` names there, or any session
/// when the room was never read. Every readable room refreshes `known`.
pub(super) fn scan_known(
    rooms_dir: &Path,
    session: &str,
    known: &mut std::collections::HashMap<RoomId, String>,
) -> Result<Option<RoomId>, StoreError> {
    let mut unsure: Option<StoreError> = None;
    for entry in std::fs::read_dir(rooms_dir).map_err(io("listing the rooms"))? {
        let entry = entry.map_err(io("listing the rooms"))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Ok(room) = RoomId::parse(&name) else {
            continue;
        };
        let path = entry.path();
        let read = entry
            .metadata()
            .map_err(io("reading a room directory"))
            .and_then(|meta| judge(&path, &meta, true))
            .and_then(|()| read_local(&path));
        match read {
            Ok(state) => {
                if state.session == session {
                    known.insert(room, state.session);
                    return Ok(Some(room));
                }
                known.insert(room, state.session);
            }
            Err(error) => match known.get(&room) {
                Some(held) if held == session => return Err(error),
                Some(_) => {}
                None => {
                    unsure.get_or_insert(error);
                }
            },
        }
    }
    unsure.map_or(Ok(None), Err)
}

/// The room `session` is bound to in `data_dir`, if any. Binding appears atomically with its
/// room, so this needs no lock.
///
/// # Errors
///
/// The session identifier is invalid, or a room in the data directory is unsafe or unreadable.
pub fn bound_room(data_dir: &Path, session: &str) -> Result<Option<RoomId>, StoreError> {
    check_session(session)?;
    let rooms = data_dir.join(ROOMS_DIR);
    if !check_dir_opt(&rooms)? {
        return Ok(None);
    }
    scan(&rooms, session)
}

/// [`bound_room`] for the provider gate: see [`scan_known`].
pub(super) fn bound_room_known(
    data_dir: &Path,
    session: &str,
    known: &mut std::collections::HashMap<RoomId, String>,
) -> Result<Option<RoomId>, StoreError> {
    check_session(session)?;
    let rooms = data_dir.join(ROOMS_DIR);
    if !check_dir_opt(&rooms)? {
        return Ok(None);
    }
    scan_known(&rooms, session, known)
}
