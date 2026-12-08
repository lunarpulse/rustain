//! Inherited-environment omission at the final command-construction boundary
//! (Story Q-6 AC1; D-23/EQ-4, D-35).
//!
//! The Bash tool and the MCP stdio launcher both call [`omit_app_credentials`]
//! on the command they are about to spawn. The parent process environment is
//! neither mutated nor inspected for output: the child simply never inherits an
//! app-owned credential variable. Everything else the child needs — `PATH`,
//! locale and runtime settings — is inherited unchanged.
//!
//! The name list is `domain::services::app_credentials`; this module only
//! applies it to a `Command`.

use crate::domain::services::app_credentials::{MCP_AUTH_ENV_PREFIX, known_credential_names};

/// Remove every app-owned credential variable from `cmd`'s inherited
/// environment. Variables set explicitly on `cmd` *after* this call are kept:
/// an MCP server's own `env` entries are applied afterwards.
pub fn omit_app_credentials(cmd: &mut tokio::process::Command) {
    for name in known_credential_names() {
        cmd.env_remove(name);
    }
    // The MCP auth-token family has a per-server suffix, so it is matched by
    // prefix against the names actually present.
    for (name, _) in std::env::vars_os() {
        if name
            .to_str()
            .is_some_and(|name| name.starts_with(MCP_AUTH_ENV_PREFIX))
        {
            cmd.env_remove(name);
        }
    }
}

/// Story 23.1 (review M1): start the child in a new session (`setsid`): no
/// controlling terminal, so it cannot inject keystrokes into the terminal
/// rustain runs in, and it leads its own process group (the MCP shutdown
/// stops that group). Its order relative to the sandbox's `pre_exec` does not
/// matter: `setsid` is not a filesystem access.
pub fn new_session(cmd: &mut tokio::process::Command) {
    #[cfg(unix)]
    // SAFETY: runs after fork, before exec; setsid is async-signal-safe and the
    // error is a raw errno (no allocation).
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

/// Story 23.11: the reserved credential subtree whose children are not proved
/// unable to read it. Installed at startup only when exclusion is NOT proved.
static GRANT_GUARD: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Remember `root` (`<data dir>/mcp-oauth`) as a subtree unconfined children
/// could read.
pub fn install_grant_guard(root: std::path::PathBuf) {
    let _ = GRANT_GUARD.set(root);
}

/// Whether stored grant records exist under `root`.
///
/// Absent or an empty, readable directory: no grants. Anything populated,
/// unreadable or not a plain directory counts as present (never as empty).
pub fn grants_present(root: &std::path::Path) -> bool {
    let grants = root.join("grants");
    match std::fs::symlink_metadata(&grants) {
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        Ok(meta) if meta.is_dir() => match std::fs::read_dir(&grants) {
            Ok(mut entries) => entries.next().is_some(),
            Err(_) => true,
        },
        Ok(_) => true,
    }
}

/// A fixed refusal text when a child about to be launched could read stored
/// grants: they exist and the sandbox does not exclude the subtree.
pub fn grant_guard_refusal() -> Option<&'static str> {
    let root = GRANT_GUARD.get()?;
    grants_present(root).then_some(
        "child launch refused: stored MCP credentials exist and this child cannot be proved unable to read them",
    )
}

#[cfg(test)]
mod grant_guard_tests {
    use super::*;

    #[test]
    fn grants_present_distinguishes_absent_from_any_other_state() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!grants_present(dir.path()));
        std::fs::create_dir(dir.path().join("grants")).unwrap();
        assert!(
            !grants_present(dir.path()),
            "an empty readable directory holds no grant"
        );
        std::fs::write(dir.path().join("grants/x.json"), "{}").unwrap();
        assert!(grants_present(dir.path()));
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/nonexistent", other.path().join("grants")).unwrap();
        assert!(
            grants_present(other.path()),
            "a dangling link is not absence"
        );
    }
}
