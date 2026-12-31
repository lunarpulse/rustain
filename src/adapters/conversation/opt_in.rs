//! The operator's pairing-time opt-in to conversation (Story 26.7, AC6).
//!
//! The by-hand journey of two machines must not need a hand-edited profile. At pairing the
//! local operator may say, with one explicit act (`rustain pair --talk`, or `/pair talk` in
//! the TUI), that this host's agent and the peer may talk. Rustain then records the peer here,
//! in a file of its own in the operator's config directory: the same operator-owned place as
//! the profile, never a workspace file, never something a peer, a model tool call or a remote
//! link can write.
//!
//! It is a file beside the profile, not a section of it, because the default profile is
//! built in (there is nothing to edit) and a profile the operator wrote by hand must stay as
//! they wrote it. The policy loader reads this file under the profile
//! ([`super::policy::ConversationPolicy::load_selection`]):
//!
//! * an entry here only *adds* a rule for a peer the profile does not list; a rule written in
//!   the profile for the same peer always wins, and an explicit `enabled = false` there keeps
//!   conversation off;
//! * an entry grants `accept = "allow"` and `agent_sends = true` and nothing else: the
//!   interrupt permission is never granted from here;
//! * the file is read at every lookup, so a later opt-in or a revoke acts on a running daemon
//!   that composed conversation already.
//!
//! The file is only ever changed by appending one block or removing one block, under a lock,
//! through an atomic replacement; every other byte of it (a note, a hand-added entry) is kept.
//! A file that cannot be read as what it should be is never overwritten.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::policy::{Accept, PeerRule};
use crate::domain::models::PeerId;

/// The file's name in the config directory.
pub const FILE_NAME: &str = "conversation-opt-in.toml";

/// More than this is not a file this module wrote.
const MAX_BYTES: u64 = 64 * 1024;

const HEADER: &str = "# Conversation opt-ins made with `rustain pair` (--talk or /pair talk).\n\
# Each block lets your agent and that peer talk. `rustain peer revoke <peer>` removes its block.\n\
# A rule for the same peer in your profile wins over a block here.\n";

/// What [`OptInStore::add`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Added {
    /// A block for the peer was written.
    New,
    /// The file already carried a block for the peer; nothing changed.
    Present,
}

/// The operator's opt-in file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptInStore {
    path: PathBuf,
}

fn header_of(peer: &PeerId) -> String {
    format!("[peers.\"{}\"]", peer.as_str())
}

fn block_of(peer: &PeerId) -> String {
    format!(
        "# opt-in: {id}\n{header}\naccept = \"allow\"\nagent_sends = true\n",
        id = peer.as_str(),
        header = header_of(peer)
    )
}

/// The peers a file's text names, each with the rule the opt-in grants. Strict: anything this
/// module does not write is refused, so a file that was edited into something wider cannot
/// widen policy silently (the interrupt permission, above all).
fn parse(text: &str) -> Result<HashMap<PeerId, PeerRule>, String> {
    let table: toml::Table = toml::from_str(text).map_err(|_| "it is not valid TOML".to_owned())?;
    if table.keys().any(|key| key != "peers") {
        return Err("it has a key other than the peer blocks".to_owned());
    }
    let mut peers = HashMap::new();
    let Some(listed) = table.get("peers") else {
        return Ok(peers);
    };
    let listed = listed
        .as_table()
        .ok_or_else(|| "peers is not a table".to_owned())?;
    for (id, rule) in listed {
        let peer = PeerId::parse(id.as_str()).map_err(|_| "a block is not named by a peer id")?;
        let rule = rule
            .as_table()
            .ok_or_else(|| "a peer block is not a table".to_owned())?;
        if rule
            .keys()
            .any(|key| !matches!(key.as_str(), "accept" | "agent_sends"))
        {
            return Err("a peer block has a key an opt-in does not grant".to_owned());
        }
        let accept = match rule.get("accept").map(toml::Value::as_str) {
            None | Some(Some("hold")) => Accept::Hold,
            Some(Some("allow")) => Accept::Allow,
            Some(Some("refuse")) => Accept::Refuse,
            Some(_) => return Err("accept must be hold, allow or refuse".to_owned()),
        };
        let agent_sends = match rule.get("agent_sends") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| "agent_sends must be true or false".to_owned())?,
        };
        peers.insert(
            peer,
            PeerRule {
                accept,
                can_interrupt: false,
                agent_sends,
            },
        );
    }
    Ok(peers)
}

/// `text` without the block of `peer` (its header line, the lines up to the next table, and
/// the one comment line this module puts above it). `None` when no such header line exists.
fn without_block(text: &str, peer: &PeerId) -> Option<String> {
    let header = header_of(peer);
    let note = format!("# opt-in: {}", peer.as_str());
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let at = lines.iter().position(|line| line.trim_end() == header)?;
    let start = if at > 0 && lines[at - 1].trim_end() == note {
        at - 1
    } else {
        at
    };
    let end = lines[at + 1..]
        .iter()
        .position(|line| line.trim_start().starts_with('['))
        .map_or(lines.len(), |offset| at + 1 + offset);
    let mut kept = String::with_capacity(text.len());
    lines[..start].iter().for_each(|line| kept.push_str(line));
    lines[end..].iter().for_each(|line| kept.push_str(line));
    Some(kept)
}

/// Whether `text` holds nothing but this module's header comment and blank lines.
fn is_empty_of_blocks(text: &str) -> bool {
    text.lines()
        .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
}

impl OptInStore {
    /// The store at `path` (a test names its own).
    #[must_use]
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The operator's store: [`FILE_NAME`] in the user config directory.
    ///
    /// # Errors
    ///
    /// The config directory cannot be resolved.
    pub fn in_config_dir() -> Result<Self, String> {
        let dir = crate::infrastructure::paths::config_dir()
            .map_err(|error| format!("the config directory cannot be resolved ({error})"))?;
        Ok(Self::at(dir.join(FILE_NAME)))
    }

    /// Where the file is (or would be).
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The file's text; `None` when there is no file.
    fn read_text(&self) -> Result<Option<String>, String> {
        let meta = match std::fs::symlink_metadata(&self.path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("it cannot be inspected ({error})")),
        };
        if !meta.file_type().is_file() {
            return Err("it is not a regular file".to_owned());
        }
        if meta.len() > MAX_BYTES {
            return Err("it is larger than an opt-in file can be".to_owned());
        }
        std::fs::read_to_string(&self.path)
            .map(Some)
            .map_err(|error| format!("it cannot be read ({error})"))
    }

    fn refused(&self, why: &str) -> String {
        format!("{} {why}", self.path.display())
    }

    /// Every peer the file opts in, with the rule each is granted. No file is none.
    ///
    /// # Errors
    ///
    /// The file exists and is not what this module writes; it is then read as no opt-in at
    /// all by [`Self::rule`].
    pub fn peers(&self) -> Result<HashMap<PeerId, PeerRule>, String> {
        match self.read_text().map_err(|why| self.refused(&why))? {
            None => Ok(HashMap::new()),
            Some(text) => parse(&text).map_err(|why| self.refused(&why)),
        }
    }

    /// The rule the opt-in grants `peer`. A file that cannot be read grants nothing.
    #[must_use]
    pub fn rule(&self, peer: &PeerId) -> Option<PeerRule> {
        self.peers().ok()?.get(peer).copied()
    }

    /// Opt `peer` in: append its block, keeping every other byte. Idempotent.
    ///
    /// # Errors
    ///
    /// The file is not what this module writes (nothing is changed), or the write failed.
    pub fn add(&self, peer: &PeerId) -> Result<Added, String> {
        let _lock = Lock::take(&self.path)?;
        let current = self.read_text().map_err(|why| self.refused(&why))?;
        let mut text = match current {
            Some(text) => {
                let peers = parse(&text).map_err(|why| self.refused(&why))?;
                if peers.contains_key(peer) {
                    return Ok(Added::Present);
                }
                text
            }
            None => HEADER.to_owned(),
        };
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push('\n');
        text.push_str(&block_of(peer));
        // What is about to replace the file must read back as exactly what was meant.
        if !parse(&text).is_ok_and(|peers| peers.contains_key(peer)) {
            return Err(self.refused("would not read back with the peer's block; not written"));
        }
        crate::adapters::peer_authority::write_atomically(&self.path, "conversation-opt-in", &text)
            .map_err(|why| self.refused(&format!("was not written ({why})")))?;
        Ok(Added::New)
    }

    /// Take `peer`'s block out, keeping every other byte; the file goes with its last block.
    /// `true` when a block was removed.
    ///
    /// # Errors
    ///
    /// The file is not what this module writes (nothing is changed), or the write failed.
    pub fn remove(&self, peer: &PeerId) -> Result<bool, String> {
        // No file, nothing to take out: and no directory is made or locked for that.
        if matches!(
            std::fs::symlink_metadata(&self.path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        ) {
            return Ok(false);
        }
        let _lock = Lock::take(&self.path)?;
        let Some(text) = self.read_text().map_err(|why| self.refused(&why))? else {
            return Ok(false);
        };
        let peers = parse(&text).map_err(|why| self.refused(&why))?;
        if !peers.contains_key(peer) {
            return Ok(false);
        }
        let Some(kept) = without_block(&text, peer) else {
            return Err(self
                .refused("names the peer in a form this module did not write; remove it by hand"));
        };
        if !parse(&kept).is_ok_and(|rest| !rest.contains_key(peer) && rest.len() + 1 == peers.len())
        {
            return Err(self.refused("would not read back without only that block; not written"));
        }
        if is_empty_of_blocks(&kept) {
            std::fs::remove_file(&self.path)
                .map_err(|why| self.refused(&format!("was not removed ({why})")))?;
        } else {
            crate::adapters::peer_authority::write_atomically(
                &self.path,
                "conversation-opt-in",
                &kept,
            )
            .map_err(|why| self.refused(&format!("was not written ({why})")))?;
        }
        Ok(true)
    }
}

/// What `peer revoke` says about the opt-in of the peer it just removed: the opt-in goes with
/// the pairing it was made for. `None` when this peer had none (nothing to say).
#[must_use]
pub fn forget(peer: &PeerId) -> Option<String> {
    forget_in(&OptInStore::in_config_dir().ok()?, peer)
}

/// [`forget`] on a named store.
#[must_use]
pub fn forget_in(store: &OptInStore, peer: &PeerId) -> Option<String> {
    match store.remove(peer) {
        Ok(true) => Some("Removed: the conversation opt-in made at pairing.".to_owned()),
        Ok(false) => None,
        Err(why) => Some(format!(
            "The conversation opt-in made at pairing could not be removed ({why}). The peer is \
             no longer admitted, so it grants nothing; remove its block by hand."
        )),
    }
}

/// An exclusive advisory lock on the file's directory, held for one read-modify-write: no
/// lock file is left behind.
struct Lock {
    #[cfg(unix)]
    _dir: std::fs::File,
}

impl Lock {
    #[cfg(unix)]
    fn take(path: &Path) -> Result<Self, String> {
        use std::os::fd::AsRawFd as _;
        let parent = path
            .parent()
            .ok_or_else(|| format!("{} has no directory", path.display()))?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("{} cannot be made ({error})", parent.display()))?;
        let dir = std::fs::File::open(parent)
            .map_err(|error| format!("{} cannot be opened ({error})", parent.display()))?;
        // SAFETY: the descriptor is owned by `dir`, which outlives the call.
        if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "{} cannot be locked ({})",
                parent.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self { _dir: dir })
    }

    #[cfg(not(unix))]
    fn take(_path: &Path) -> Result<Self, String> {
        Ok(Self {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(n: u8) -> PeerId {
        PeerId::from_public_key(&[n; 32]).unwrap()
    }

    fn store() -> (tempfile::TempDir, OptInStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = OptInStore::at(dir.path().join(FILE_NAME));
        (dir, store)
    }

    #[test]
    fn an_opt_in_grants_allow_and_agent_sends_and_never_the_interrupt() {
        let (_dir, store) = store();
        assert_eq!(store.add(&peer(1)), Ok(Added::New));
        let rule = store.rule(&peer(1)).expect("opted in");
        assert_eq!(rule.accept, Accept::Allow);
        assert!(rule.agent_sends);
        assert!(!rule.can_interrupt);
        assert_eq!(store.rule(&peer(2)), None, "another peer is not opted in");
    }

    #[test]
    fn adding_twice_changes_nothing_and_keeps_hand_written_bytes() {
        let (_dir, store) = store();
        std::fs::write(store.path(), "# my note\n[peers.\"1220aa\"]\n").unwrap();
        // A hand-added block that is not a peer id is not something to build on.
        assert!(store.add(&peer(1)).is_err());
        assert_eq!(
            std::fs::read_to_string(store.path()).unwrap(),
            "# my note\n[peers.\"1220aa\"]\n",
            "an unreadable file is never overwritten"
        );
        std::fs::remove_file(store.path()).unwrap();

        assert_eq!(store.add(&peer(1)), Ok(Added::New));
        let first = std::fs::read_to_string(store.path()).unwrap();
        assert_eq!(store.add(&peer(1)), Ok(Added::Present));
        assert_eq!(std::fs::read_to_string(store.path()).unwrap(), first);
        let with_note = format!("# kept\n{first}");
        std::fs::write(store.path(), &with_note).unwrap();
        assert_eq!(store.add(&peer(2)), Ok(Added::New));
        let after = std::fs::read_to_string(store.path()).unwrap();
        assert!(after.starts_with(&with_note), "{after}");
        assert!(store.rule(&peer(1)).is_some() && store.rule(&peer(2)).is_some());
    }

    #[test]
    fn remove_takes_only_that_block_and_the_file_goes_with_the_last_one() {
        let (_dir, store) = store();
        store.add(&peer(1)).unwrap();
        store.add(&peer(2)).unwrap();
        assert_eq!(store.remove(&peer(3)), Ok(false));
        assert_eq!(store.remove(&peer(1)), Ok(true));
        assert_eq!(store.rule(&peer(1)), None);
        assert!(store.rule(&peer(2)).is_some(), "the other block stays");
        assert!(store.path().exists());
        assert_eq!(store.remove(&peer(2)), Ok(true));
        assert!(!store.path().exists(), "nothing left, so no file");
        assert_eq!(store.remove(&peer(2)), Ok(false));
    }

    #[test]
    fn a_file_that_grants_more_than_an_opt_in_reads_as_no_opt_in() {
        let (_dir, store) = store();
        let id = peer(1);
        std::fs::write(
            store.path(),
            format!(
                "[peers.\"{}\"]\naccept = \"allow\"\ncan_interrupt = true\n",
                id.as_str()
            ),
        )
        .unwrap();
        assert!(store.peers().is_err());
        assert_eq!(store.rule(&id), None, "fail closed");
        assert!(store.add(&peer(2)).is_err(), "and never overwritten");
        assert!(store.remove(&id).is_err());
    }

    #[test]
    fn revoke_says_what_it_removed_and_is_silent_for_a_peer_that_never_opted_in() {
        let (_dir, store) = store();
        assert_eq!(forget_in(&store, &peer(1)), None);
        store.add(&peer(1)).unwrap();
        assert!(forget_in(&store, &peer(1)).is_some_and(|line| line.starts_with("Removed")));
        assert_eq!(forget_in(&store, &peer(1)), None);
        std::fs::write(store.path(), "peers = 3\n").unwrap();
        let said = forget_in(&store, &peer(1)).expect("an unreadable file is said");
        assert!(said.contains("could not be removed"), "{said}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_not_followed() {
        let (dir, store) = store();
        let target = dir.path().join("elsewhere.toml");
        std::fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, store.path()).unwrap();
        assert!(store.peers().is_err());
        assert!(store.add(&peer(1)).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
    }
}
