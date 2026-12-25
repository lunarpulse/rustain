//! The operation behind "Turn rooms on" and "Turn rooms off" (Story 28.1, slice 7 unit A):
//! [`set_rooms`] changes the one key `[rooms] enabled` in the user's configuration file and
//! nothing else.
//!
//! The file is edited as text: only the bytes of that value (or one inserted line, or one
//! appended table) change, so comments, order, every other key and the operator's spelling
//! survive. Every edit is checked by reading the result back: it must parse to exactly the old
//! document with `rooms.enabled` set, or nothing is written. A layout this cannot edit safely
//! is refused, never guessed at (the same discipline as `rustain init`'s channel step).
//!
//! The write is one critical section: an exclusive lock on the file's directory, a fresh read
//! under it, the edit, a synced temporary file, a rename and a sync of the directory. The lock
//! is the directory itself (opened without following a link), so no lock file is left beside
//! the file, which may live in a repository. A symbolic link at the configuration path stays a
//! link; the file it points at is the one edited, and the lock is that file's resolved
//! directory, so every name of it excludes every other.
//!
//! Nothing an error says carries a path or any text of the file: the setting's name and the
//! layer that decides it are all the operator reads.

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;
use thiserror::Error;

use crate::domain::models::RoomsSettingSource;

/// A configuration file larger than this is not read.
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
/// Another rustain edits a file for a moment only; a longer wait means it is wedged.
const LOCK_PATIENCE: Duration = Duration::from_secs(5);
const LOCK_POLL: Duration = Duration::from_millis(2);

/// The layer above the user configuration that decides `rooms.enabled`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecidingLayer {
    /// A `-c rooms.enabled=...` override.
    Override,
    /// The `RUSTAIN_ROOMS__ENABLED` environment variable.
    Environment,
    /// The file named with `--config-file`.
    ExplicitFile,
}

impl DecidingLayer {
    fn words(self) -> &'static str {
        match self {
            Self::Override => "a -c override",
            Self::Environment => "the RUSTAIN_ROOMS__ENABLED environment variable",
            Self::ExplicitFile => "the file named with --config-file",
        }
    }
}

/// Why the setting was not changed. Every refusal leaves the configuration file as it was
/// (a failure of the final directory sync, `Io { step: "syncing the directory", .. }`, is the
/// one case where the new bytes may already be in place). None carries a path or text from the
/// file.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum SettingRefusal {
    /// A layer above the user configuration decides the value; writing the file would change
    /// nothing.
    #[error("rooms.enabled is decided by {}; change it there", .0.words())]
    HigherLayer(DecidingLayer),
    /// Some session of this data directory is still a member of a room.
    #[error(
        "rooms.enabled stays on while a session of this data directory is still a member of a \
         room; leave the room first"
    )]
    MembershipCurrent,
    /// The file is not TOML, is not UTF-8, is too large, or `rooms` is not a table.
    #[error("the user configuration cannot be read; rooms.enabled was not changed")]
    Malformed,
    /// The file parses but its layout around `[rooms]` cannot be edited without guessing.
    #[error(
        "the user configuration has a layout that cannot be edited safely; rooms.enabled was \
         not changed"
    )]
    Layout,
    /// The configuration path is not a regular file (or a link to one).
    #[error("the user configuration is not a regular file; rooms.enabled was not changed")]
    Unwritable,
    /// Another rustain kept the edit lock for the whole wait.
    #[error("another rustain is editing the user configuration; try again")]
    Busy,
    /// A file operation failed. Whether it may have partly happened is in `step`.
    #[error("rooms.enabled was not saved: {step} failed ({kind})")]
    Io {
        step: &'static str,
        kind: std::io::ErrorKind,
    },
}

fn io(step: &'static str) -> impl FnOnce(std::io::Error) -> SettingRefusal {
    move |error| SettingRefusal::Io {
        step,
        kind: error.kind(),
    }
}

/// Turn rooms on (`enable`) or off in the user configuration at `config`, and answer the new
/// effective source of `rooms.enabled`: always [`RoomsSettingSource::User`], because the user
/// file now states the value.
///
/// `effective` is the source the running configuration reports. A `-c` override, the
/// environment and an explicit `--config-file` rank above the user file, so a write could not
/// change the outcome: those are refused before anything is touched (no lock, no file).
/// `membership_is_current` answers whether any session of this data directory still has a
/// current room membership. It is asked only when turning off, under the edit lock after the
/// file was read, and must answer `true` when the projection cannot be read: turning rooms off
/// while a member exists would leave a member that can no longer sign.
///
/// The configuration file is the user's: comments, order, other keys and permissions survive,
/// a file that does not parse is refused untouched, a missing file (and its directory) is
/// created, and a symbolic link at `config` is followed and left in place.
///
/// **The caller must have checked the writer lease** (the daemon's writer front door) before
/// calling: this function changes durable operator state and knows nothing of who may ask.
///
/// The call blocks on file operations; run it on a blocking worker. The new file keeps the
/// mode of the old one (a new file is `0600`); its owner and group are those of the process.
///
/// # Errors
///
/// A [`SettingRefusal`]; the file is unchanged unless the refusal is an
/// [`SettingRefusal::Io`] of the final directory sync.
pub fn set_rooms(
    config: &Path,
    effective: &RoomsSettingSource,
    enable: bool,
    membership_is_current: impl FnOnce() -> bool,
) -> Result<RoomsSettingSource, SettingRefusal> {
    match effective {
        RoomsSettingSource::Override => {
            return Err(SettingRefusal::HigherLayer(DecidingLayer::Override));
        }
        RoomsSettingSource::Environment => {
            return Err(SettingRefusal::HigherLayer(DecidingLayer::Environment));
        }
        RoomsSettingSource::ExplicitFile(_) => {
            return Err(SettingRefusal::HigherLayer(DecidingLayer::ExplicitFile));
        }
        RoomsSettingSource::Default | RoomsSettingSource::User => {}
    }
    let target = resolve_target(config)?;
    let _lock = lock_directory(&target)?;
    let (original, permissions) = read_current(&target)?;
    if !enable && membership_is_current() {
        return Err(SettingRefusal::MembershipCurrent);
    }
    if let Some(edited) = edit(&original, enable)? {
        publish(&target, permissions, &edited)?;
    }
    Ok(RoomsSettingSource::User)
}

/// The file that is really edited: `config` with every link resolved. An absent file resolves to its name in its (created) directory.
fn resolve_target(config: &Path) -> Result<PathBuf, SettingRefusal> {
    match std::fs::symlink_metadata(config) {
        Ok(_) => {
            let resolved = std::fs::canonicalize(config).map_err(io("resolving the file"))?;
            let meta = std::fs::metadata(&resolved).map_err(io("reading the file's metadata"))?;
            if meta.is_file() {
                Ok(resolved)
            } else {
                Err(SettingRefusal::Unwritable)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let name = config.file_name().ok_or(SettingRefusal::Unwritable)?;
            let parent = match config.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            };
            std::fs::create_dir_all(parent).map_err(io("creating the directory"))?;
            let parent = std::fs::canonicalize(parent).map_err(io("resolving the directory"))?;
            Ok(parent.join(name))
        }
        Err(error) => Err(io("reading the file's metadata")(error)),
    }
}

/// Take the exclusive lock of the directory that holds `target`, waiting at most
/// [`LOCK_PATIENCE`]. The directory is opened without following a link, so a path swapped for a
/// link after it was resolved is refused. `flock` belongs to the open file description, so two
/// threads of one process exclude each other exactly as two processes do. Nothing is created.
fn lock_directory(target: &Path) -> Result<File, SettingRefusal> {
    let dir = target.parent().ok_or(SettingRefusal::Unwritable)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)
        .map_err(io("opening the edit lock"))?;
    let give_up = Instant::now() + LOCK_PATIENCE;
    loop {
        // SAFETY: `file` owns a valid descriptor for the whole call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock {
            return Err(io("taking the edit lock")(error));
        }
        if Instant::now() >= give_up {
            return Err(SettingRefusal::Busy);
        }
        std::thread::sleep(LOCK_POLL);
    }
}

/// The file's text and permissions, read under the lock; an absent file is empty text with no
/// permissions.
fn read_current(target: &Path) -> Result<(String, Option<std::fs::Permissions>), SettingRefusal> {
    let mut file = match File::open(target) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((String::new(), None));
        }
        Err(error) => return Err(io("opening the file")(error)),
    };
    let meta = file.metadata().map_err(io("reading the file's metadata"))?;
    if !meta.is_file() {
        return Err(SettingRefusal::Unwritable);
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io("reading the file"))?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(SettingRefusal::Malformed);
    }
    let text = String::from_utf8(bytes).map_err(|_| SettingRefusal::Malformed)?;
    Ok((text, Some(meta.permissions())))
}

/// Replace `target` with `body`: a synced temporary file in the same directory, the old file's
/// mode, a rename, and a sync of the directory so the new name is durable.
fn publish(
    target: &Path,
    permissions: Option<std::fs::Permissions>,
    body: &str,
) -> Result<(), SettingRefusal> {
    let dir = target.parent().ok_or(SettingRefusal::Unwritable)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".rooms-setting-")
        .suffix(".tmp")
        .rand_bytes(12)
        .tempfile_in(dir)
        .map_err(io("creating a temporary file"))?;
    temporary
        .write_all(body.as_bytes())
        .map_err(io("writing a temporary file"))?;
    if let Some(permissions) = permissions {
        temporary
            .as_file()
            .set_permissions(permissions)
            .map_err(io("keeping the file's mode"))?;
    }
    temporary
        .as_file()
        .sync_all()
        .map_err(io("syncing a temporary file"))?;
    temporary
        .persist(target)
        .map_err(|error| io("replacing the file")(error.error))?;
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(io("syncing the directory"))
}

/// The two things the edit needs from the document, with the position of the value.
#[derive(Deserialize)]
struct Document {
    rooms: Option<RoomsTable>,
}

#[derive(Deserialize)]
struct RoomsTable {
    enabled: Option<toml::Spanned<toml::Value>>,
}

/// The text with `rooms.enabled = enable`, or `None` when it already says so.
fn edit(original: &str, enable: bool) -> Result<Option<String>, SettingRefusal> {
    let before: toml::Table = toml::from_str(original).map_err(|_| SettingRefusal::Malformed)?;
    let document: Document = toml::from_str(original).map_err(|_| SettingRefusal::Malformed)?;
    let word = if enable { "true" } else { "false" };
    let edited = match document.rooms.and_then(|rooms| rooms.enabled) {
        Some(value) => {
            if *value.get_ref() == toml::Value::Boolean(enable) {
                return Ok(None);
            }
            let span = value.span();
            let (head, tail) = original
                .get(..span.start)
                .zip(original.get(span.end..))
                .ok_or(SettingRefusal::Layout)?;
            format!("{head}{word}{tail}")
        }
        None if before.contains_key("rooms") => {
            let at = rooms_header_end(original).ok_or(SettingRefusal::Layout)?;
            let newline = newline_at(original, at);
            let (head, tail) = original.split_at(at);
            let lead = if head.ends_with('\n') { "" } else { newline };
            format!("{head}{lead}enabled = {word}{newline}{tail}")
        }
        None => {
            let newline = if original.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            let mut out = original.to_owned();
            if !out.is_empty() {
                if !out.ends_with('\n') {
                    out.push_str(newline);
                }
                out.push_str(newline);
            }
            out.push_str(&format!("[rooms]{newline}enabled = {word}{newline}"));
            out
        }
    };
    // The result must be exactly the old document with the one key set.
    let mut expected = before;
    expected
        .entry("rooms")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or(SettingRefusal::Layout)?
        .insert("enabled".to_owned(), toml::Value::Boolean(enable));
    match toml::from_str::<toml::Table>(&edited) {
        Ok(after) if after == expected => Ok(Some(edited)),
        _ => Err(SettingRefusal::Layout),
    }
}

/// The line ending of the line that ends at byte `end`.
fn newline_at(text: &str, end: usize) -> &'static str {
    if text[..end].ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// The offset just after the line that opens `[rooms]` (any spelling TOML allows for the
/// header, a trailing comment included).
fn rooms_header_end(text: &str) -> Option<usize> {
    let mut end = 0;
    for line in text.split_inclusive('\n') {
        end += line.len();
        if is_rooms_header(line) {
            return Some(end);
        }
    }
    None
}

fn is_rooms_header(line: &str) -> bool {
    let line = line.trim_start();
    if !line.starts_with('[') || line.starts_with("[[") {
        return false;
    }
    let Some(close) = line.find(']') else {
        return false;
    };
    let rest = line[close + 1..].trim_start();
    if !(rest.is_empty() || rest.starts_with('#')) {
        return false;
    }
    toml::from_str::<toml::Table>(&line[..=close]).is_ok_and(|table| {
        table.len() == 1
            && table
                .get("rooms")
                .and_then(toml::Value::as_table)
                .is_some_and(toml::Table::is_empty)
    })
}

#[cfg(test)]
#[path = "setting_tests.rs"]
mod tests;
