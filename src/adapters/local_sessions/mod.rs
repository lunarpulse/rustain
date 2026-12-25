//! Same-user live session discovery (Story 27.1 Task 1, ADR-27-1-01).
//!
//! An operator who starts a daemon with `RUSTAIN_LOCAL_SESSIONS=1` publishes a
//! live presence record under a private per-account registry. `rustain sessions
//! list` and the registered `list_sessions` tool read that registry and ask each
//! entry's dedicated Unix-domain socket for one fact: whether its turn owner is
//! `busy` or `idle`. Nothing else is projected: no path, name, model, PID or
//! history. A listed session is a peer, not an owned agent, and discovery never
//! carries content, wakes a session or grants any writer authority.
//!
//! Authority comes from three independent checks, none of them a name or path:
//!
//! 1. the registry and every entry is opened through held directory
//!    descriptors without following links and must be owned by the effective
//!    UID with mode 0700 / 0600 and no ACL ([`fsx`]);
//! 2. the kernel's peer credentials on the connected socket (`SO_PEERCRED`)
//!    must name the same UID, and for the client side the PID the registration
//!    pinned ([`server`], [`lister`]);
//! 3. the responder must prove possession of the incarnation's Ed25519 key, whose
//!    public half the client pinned from the opened registration, over a fresh
//!    connection-bound challenge ([`wire`]).
//!
//! Daemon-to-daemon `content` and `receipt` operations ([`exchange`], [`server`])
//! add the reverse proof: the listener opens the initiator's own registration,
//! requires its PID to equal the socket's kernel PID, and verifies the initiator's
//! signature before any frame reaches the inbox. The scope a registration carries
//! is for that receiver only and is never listed.
//!
//! The mesh needs `SO_PEERCRED` and `/proc/self/fd`, so it is Linux-only. On any
//! other platform the opt-in and the `sessions` command refuse with
//! [`UNSUPPORTED`]; authentication is never weakened.

/// The operator's launch-environment opt-in. Only the exact value `1` enables it.
pub const OPT_IN_ENV: &str = "RUSTAIN_LOCAL_SESSIONS";

/// Said instead of weakening authentication where the mesh cannot be enforced.
pub const UNSUPPORTED: &str = "local session discovery needs Linux peer credentials \
     (SO_PEERCRED) and is not supported on this platform";

/// Whether an `OPT_IN_ENV` value turns the mesh on: exactly `1`, nothing else.
pub fn opt_in_value(value: Option<&str>) -> bool {
    value == Some("1")
}

/// Whether this process was launched with the opt-in.
pub fn opt_in_enabled() -> bool {
    opt_in_value(crate::infrastructure::utils::env_var_raw(OPT_IN_ENV).as_deref())
}

/// What a daemon tells its `list_sessions` tool about itself: where the registry
/// is and which row is this session's own. Present only for an opted-in daemon.
#[derive(Clone, Debug)]
pub struct SessionsBinding {
    pub base: std::path::PathBuf,
    pub selector: OwnSelector,
    /// Where the sender appears once the mesh is serving; `send_session_message` is
    /// offered only then.
    #[cfg(target_os = "linux")]
    pub send: send_tool::SendSlot,
}

/// The selector of this session's own row, shared between the daemon that republishes it
/// when the session is replaced and the tool that marks the row. `None` while the session
/// is not listed, so that no stale selector is ever marked as this session.
#[derive(Clone, Debug)]
pub struct OwnSelector(std::sync::Arc<parking_lot::RwLock<Option<String>>>);

impl OwnSelector {
    #[must_use]
    pub fn new(selector: String) -> Self {
        Self(std::sync::Arc::new(parking_lot::RwLock::new(Some(
            selector,
        ))))
    }

    #[must_use]
    pub fn get(&self) -> Option<String> {
        self.0.read().clone()
    }

    pub fn set(&self, selector: Option<String>) {
        *self.0.write() = selector;
    }
}

/// Largest registration descriptor a reader accepts.
pub const MAX_REGISTRATION_BYTES: u64 = 4096;
/// Largest wire frame either side accepts; a longer declared length is refused
/// before any body is allocated.
pub const MAX_FRAME_BYTES: usize = 4096;
/// Largest content frame: a 32 KiB text can grow sixfold when JSON escapes it.
/// Accepted only after both proofs; every other frame keeps [`MAX_FRAME_BYTES`].
pub const MAX_CONTENT_FRAME_BYTES: usize = 200 * 1024;
/// Candidate directories one listing inspects at most.
pub const MAX_CANDIDATES: usize = 256;
/// Live probes one listing runs at once.
pub const MAX_CONCURRENT_PROBES: usize = 8;
/// Per-probe deadline.
pub const PROBE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(1);
/// Whole-listing deadline.
pub const TOTAL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3);
/// Concurrent mesh handlers one daemon serves, across all listeners.
pub const MAX_MESH_HANDLERS: usize = 16;
/// Server-side deadline for a whole handshake.
pub const HANDSHAKE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg(target_os = "linux")]
pub mod exchange;
#[cfg(target_os = "linux")]
pub mod fsx;
#[cfg(target_os = "linux")]
pub mod link;
#[cfg(target_os = "linux")]
pub mod lister;
#[cfg(target_os = "linux")]
pub mod registry;
#[cfg(target_os = "linux")]
pub mod send_tool;
#[cfg(target_os = "linux")]
pub mod server;
#[cfg(target_os = "linux")]
pub mod tool;
#[cfg(target_os = "linux")]
pub mod wire;

#[cfg(all(test, target_os = "linux"))]
mod exchange_tests;
#[cfg(all(test, target_os = "linux"))]
mod link_tests;
#[cfg(all(test, target_os = "linux"))]
mod tests;

#[cfg(test)]
mod opt_in_tests {
    use super::opt_in_value;

    #[test]
    fn only_the_exact_value_one_enables_the_mesh() {
        assert!(opt_in_value(Some("1")));
        for value in [
            None,
            Some(""),
            Some("0"),
            Some("true"),
            Some("yes"),
            Some(" 1"),
            Some("1 "),
        ] {
            assert!(!opt_in_value(value), "{value:?} must leave the mesh off");
        }
    }
}
