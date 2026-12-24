use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Return the configured data-root spelling without creating anything.
pub(crate) fn data_dir_path() -> Result<PathBuf> {
    let override_dir = std::env::var_os("RUSTAIN_DATA_DIR"); // CONFORMANCE_EXCEPTION: path bootstrap
    if let Some(dir) = override_dir.filter(|dir| !dir.to_str().is_some_and(|s| s.trim().is_empty()))
    {
        let path = PathBuf::from(dir);
        anyhow::ensure!(path.is_absolute(), "RUSTAIN_DATA_DIR must be absolute");
        return Ok(path);
    }
    Ok(dirs::home_dir()
        .context("Could not determine home directory")?
        .join(".rustain"))
}

/// The reserved credential namespace of MCP OAuth (`<data dir>/mcp-oauth`).
/// Reserved in every build: the sandbox denies it to tool children whether or
/// not this binary can create grants, so a grant left by an opt-in build stays
/// unreadable to a default build's children.
pub(crate) fn mcp_oauth_root() -> Result<PathBuf> {
    Ok(data_dir_path()?.join("mcp-oauth"))
}

/// The reserved private namespace of the paired conversation (`<data dir>/conversation`):
/// the sender's attempt store lives here, never in a workspace, and the sandbox denies it
/// to tool children whole (Story 26.3, ADR-26-3-01 §2).
pub(crate) fn conversation_root() -> Result<PathBuf> {
    Ok(data_dir_path()?.join("conversation"))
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

/// Create `dir` with any missing ancestors, owner-only itself, and make the whole chain of
/// names durable. The names are synced whether or not this call created them: another starter
/// may have created one and stopped before its own sync, and a name being visible says nothing
/// about its being on disk. An existing `dir` is judged on a descriptor opened without
/// following a link, so nothing else is ever given its mode.
#[cfg(unix)]
fn create_private_chain(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?
        .set_permissions(std::fs::Permissions::from_mode(0o700))?;
    sync_chain(dir)
}

/// Sync the parent of `dir` and of each ancestor this account owns: those are the names it may
/// have created. The walk ends below the first directory of another account.
#[cfg(unix)]
fn sync_chain(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    let account = unsafe { libc::geteuid() };
    let physical = std::fs::canonicalize(dir)?;
    for path in physical.ancestors() {
        let Some(parent) = path.parent() else { break };
        if std::fs::metadata(path)?.uid() != account {
            break;
        }
        match sync_dir(parent) {
            Ok(()) => {}
            // A parent this account may not even read (a home directory's, on some hosts) had
            // its entry made by another account, long before this one ran.
            Err(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    && std::fs::metadata(parent)?.uid() != account => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn create_private_chain(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// The sender attempt-store directory, created owner-only on first use.
pub fn conversation_attempts_dir() -> Result<PathBuf> {
    let dir = conversation_root()?;
    create_private_chain(&dir)?;
    Ok(dir)
}

/// Resolve the `~/.rustain/` data directory, creating it if it doesn't exist.
pub fn data_dir() -> Result<PathBuf> {
    let dir = data_dir_path()?;
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// The fixed message when `RUSTAIN_CONFIG_DIR` names a directory that does not exist.
pub(crate) const EXPLICIT_CONFIG_DIR_MISSING: &str = "RUSTAIN_CONFIG_DIR must name an existing \
     directory that holds a config.toml; create it or fix the path";

/// Resolve the `~/.config/rustain/` config directory, creating it if it doesn't exist.
/// Override with `RUSTAIN_CONFIG_DIR` env var for testing/CI.
pub fn config_dir() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("RUSTAIN_CONFIG_DIR") {
        // CONFORMANCE_EXCEPTION: bootstrapping path resolution
        let path = PathBuf::from(dir);
        // A directory the operator NAMED is never created on their behalf and must hold a
        // config.toml: a mistyped or emptied path must not turn into no config (and, with
        // it, the bundled providers). Only the default location is created on first run.
        if !path.is_dir() || std::fs::metadata(path.join("config.toml")).is_err() {
            anyhow::bail!(EXPLICIT_CONFIG_DIR_MISSING);
        }
        return Ok(path);
    }
    let dir = dirs::config_dir()
        .context("Could not determine config directory")?
        .join("rustain");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Path to the main log file.
/// Override with `RUSTAIN_LOG_PATH` env var for testing/CI.
#[allow(dead_code)]
pub fn log_file_path() -> Result<PathBuf> {
    if let Ok(path) = std::env::var("RUSTAIN_LOG_PATH") {
        // CONFORMANCE_EXCEPTION: bootstrapping path resolution
        Ok(PathBuf::from(path))
    } else {
        Ok(data_dir()?.join("rustain.log"))
    }
}

/// Resolve the workspace directory (current working directory).
pub fn workspace_dir() -> Result<PathBuf> {
    std::env::current_dir().context("Could not determine current working directory")
}

/// Path to the workspace A2A-over-HTTP peer configuration.
pub fn workspace_a2a_config_path(workspace: &std::path::Path) -> PathBuf {
    workspace.join(".rustain").join("a2a.json")
}

/// Path to the independent workspace QUIC peer transport configuration.
pub fn workspace_p2p_config_path(workspace: &std::path::Path) -> PathBuf {
    workspace.join(".rustain").join("p2p.json")
}

/// Path to the workspace peer **reach** store (Story 18.4d, D1).
///
/// A sibling of `p2p.json`, deliberately not a field inside it: that file's
/// loader uses `deny_unknown_fields`, so a reachability key there could make the
/// whole *admission* list `Malformed` on an older binary — and a malformed
/// allowlist means this host admits no peer. Two files is the structural form of
/// `reach ≠ trust`.
pub fn workspace_p2p_reach_path(workspace: &std::path::Path) -> PathBuf {
    workspace.join(".rustain").join("p2p-reach.json")
}

/// Path to the workspace's private pairing state (Story 26.2): pending and
/// committed grants and the revoke fences that supersede them.
///
/// A sibling of `p2p.json`, outside both `p2p.json` (strict `deny_unknown_fields`
/// roster) and `a2a.json` (HTTP authority): it is bookkeeping, never a grant.
pub fn workspace_p2p_pairing_path(workspace: &std::path::Path) -> PathBuf {
    workspace.join(".rustain").join("p2p-pairing.json")
}

/// Path to the workspace relay-mode configuration (Story 18.4c, FR159).
///
/// A **third** sibling, for the same structural reason the reach store is a
/// second one: `p2p.json`'s root uses `deny_unknown_fields`, so a `relay` key
/// added there would make an older binary read the whole *admission* list as
/// `Malformed` — and a malformed allowlist means this host admits no peer. A
/// reachability addition would therefore become a silent security-posture
/// change on downgrade. Relay mode is reachability, so it lives beside the
/// allowlist and never inside it.
pub fn workspace_relay_config_path(workspace: &std::path::Path) -> PathBuf {
    workspace.join(".rustain").join("relay.json")
}

/// Resolve the `{workspace}/.claude/sessions/` directory for session persistence.
pub fn sessions_dir(workspace: &std::path::Path) -> PathBuf {
    workspace.join(".claude").join("sessions")
}

/// Resolve the `~/.rustain/usage/` directory for token-usage ledger files.
pub async fn usage_dir() -> Result<PathBuf> {
    let dir = data_dir()?.join("usage");
    tokio::fs::create_dir_all(&dir).await?;
    Ok(dir)
}

/// Path to a per-session usage ledger JSONL file.
pub async fn usage_ledger_path(session_id: &str) -> Result<PathBuf> {
    Ok(usage_dir().await?.join(format!("{}.jsonl", session_id)))
}

/// Path to the budget pause-state JSON file (Story 7.5 AC7).
/// Sync since `data_dir()` already creates the parent dir; no need to async-create.
pub fn budget_state_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("budget_state.json"))
}

/// Path to the main config file (`~/.config/rustain/config.toml`).
pub fn config_file_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.toml"))
}

/// Path to the model catalog cache JSON file (Story 7.6 AC4).
/// Sync since `data_dir()` already creates the parent dir; no need to async-create.
pub fn models_cache_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("models_cache.json"))
}

/// Path to the models.dev pricing cache JSON file (`~/.rustain/models_pricing.json`).
/// Stores the live per-million pricing snapshot fetched from models.dev.
/// Sync since `data_dir()` already creates the parent dir; no need to async-create.
pub fn models_dev_pricing_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("models_pricing.json"))
}

// ── Daemon path resolution (Story 12.1a AC-12-1a-8) ──────────────────────────
//
// "Hybrid" scoping (author decision, 2026-06-06): the PID file is
// **workspace-scoped** — `{workspace}/.rustain/daemon.pid` — consistent with all
// other workspace `.rustain/` runtime artifacts and human-discoverable. The
// socket lives under the short data-dir root —
// `{data_dir}/daemons/<workspace-hash>.sock` — so a deeply-nested workspace path
// can never push the AF_UNIX `sun_path` over its ~108-byte limit (a socket under
// `{workspace}/.rustain/daemon.sock` would). The socket path is recorded inside
// the PID file so `status`/`stop`/attach(12.2) read it rather than re-deriving.
//
// These helpers are the SINGLE SOURCE OF TRUTH for the paths (AC-12-1a-8) — no
// inline `join("daemon.pid")` is allowed elsewhere. Both honor the same
// `RUSTAIN_DATA_DIR` test override as `data_dir()`.

/// Resolve the workspace `{workspace}/.rustain/` runtime directory, creating it.
fn rustain_workspace_dir(workspace: &std::path::Path) -> Result<PathBuf> {
    let dir = workspace.join(".rustain");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// Stable per-workspace hash used in the socket filename. Canonicalizes the
/// workspace path first (so `.`/`..`/symlinks resolve to the same daemon) and
/// falls back to the raw path bytes when the path can't be canonicalized.
pub fn workspace_hash(workspace: &std::path::Path) -> String {
    let canonical = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let digest = blake3::hash(canonical.to_string_lossy().as_bytes());
    // 16 hex chars (8 bytes) — collision-free in practice, keeps `sun_path` short.
    digest.to_hex()[..16].to_string()
}

/// Path to the workspace-scoped daemon PID file (Story 12.1a AC-12-1a-8).
/// `{workspace}/.rustain/daemon.pid`.
pub fn daemon_pid_path(workspace: &std::path::Path) -> Result<PathBuf> {
    rustain_workspace_dir(workspace)?;
    Ok(daemon_pid_path_uncreated(workspace))
}

pub(crate) fn daemon_pid_path_uncreated(workspace: &std::path::Path) -> PathBuf {
    workspace.join(".rustain").join("daemon.pid")
}

/// Core logic: build socket path from an explicit `data_dir` root.
/// Extracted so tests can call it directly without mutating `RUSTAIN_DATA_DIR`.
fn daemon_socket_path_inner(
    data_dir: &std::path::Path,
    workspace: &std::path::Path,
) -> Result<PathBuf> {
    let path = daemon_socket_at(data_dir, workspace);
    let dir = path.parent().expect("daemon socket always has a directory");
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(path)
}

fn daemon_socket_at(data_dir: &std::path::Path, workspace: &std::path::Path) -> PathBuf {
    data_dir
        .join("daemons")
        .join(format!("{}.sock", workspace_hash(workspace)))
}

#[cfg(unix)]
pub(crate) fn daemon_socket_path_uncreated(workspace: &std::path::Path) -> Result<PathBuf> {
    Ok(daemon_socket_at(&data_dir_path()?, workspace))
}

/// Path to the per-workspace daemon Unix socket (Story 12.1a AC-12-1a-8).
/// `{data_dir}/daemons/<workspace-hash>.sock` — short root avoids the AF_UNIX
/// path-length limit; the hash keeps it per-workspace and collision-free.
pub fn daemon_socket_path(workspace: &std::path::Path) -> Result<PathBuf> {
    daemon_socket_path_inner(&data_dir()?, workspace)
}

/// Path to the daemon's stdio/log file (re-exec child redirects stdout+stderr
/// here). `{workspace}/.rustain/daemon.log` — discoverable alongside the PID.
pub fn daemon_log_path(workspace: &std::path::Path) -> Result<PathBuf> {
    Ok(rustain_workspace_dir(workspace)?.join("daemon.log"))
}

/// File name of the generated service file for `workspace` (Story 12.1b
/// AC-12-1b-3). Embeds the workspace hash so multiple workspaces install
/// non-colliding services (consistent with the per-workspace socket name).
/// `rustain-<hash>.service` (systemd) / `com.rustain.<hash>.plist` (launchd).
#[cfg(unix)]
pub fn daemon_service_file_name(workspace: &std::path::Path) -> String {
    let hash = workspace_hash(workspace);
    #[cfg(target_os = "macos")]
    {
        format!("com.rustain.{hash}.plist")
    }
    #[cfg(not(target_os = "macos"))]
    {
        format!("rustain-{hash}.service")
    }
}

/// launchd `Label` for `workspace` (`com.rustain.<hash>`) — the plist `Label` and
/// the basename `launchctl` addresses the agent by.
#[cfg(unix)]
pub fn daemon_service_label(workspace: &std::path::Path) -> String {
    format!("com.rustain.{}", workspace_hash(workspace))
}

/// Directory the service file installs into for the given scope (Story 12.1b
/// AC-12-1b-3). `RUSTAIN_SERVICE_DIR` overrides it for tests/CI (the isolated
/// install-root seam). Linux user units → `~/.config/systemd/user`; `--system` →
/// `/etc/systemd/system`. macOS → `~/Library/LaunchAgents` (system LaunchDaemons are
/// out of P1 scope).
#[cfg(unix)]
fn daemon_service_dir(system: bool) -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("RUSTAIN_SERVICE_DIR") {
        // CONFORMANCE_EXCEPTION: bootstrapping path resolution (test/CI override)
        return Ok(PathBuf::from(dir));
    }
    #[cfg(target_os = "macos")]
    {
        let _ = system;
        let home = dirs::home_dir().context("Could not determine home directory")?;
        Ok(home.join("Library").join("LaunchAgents"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        if system {
            Ok(PathBuf::from("/etc/systemd/system"))
        } else {
            let cfg = dirs::config_dir().context("Could not determine config directory")?;
            Ok(cfg.join("systemd").join("user"))
        }
    }
}

/// Resolved absolute path of the service file for `workspace` + scope (Story 12.1b
/// AC-12-1b-3). **Single source of truth** — `install` and `uninstall` MUST resolve
/// the identical path through this one helper. Does not touch the filesystem; the
/// installer creates the parent dir (user scope) as needed.
#[cfg(unix)]
pub fn daemon_service_path(workspace: &std::path::Path, system: bool) -> Result<PathBuf> {
    Ok(daemon_service_dir(system)?.join(daemon_service_file_name(workspace)))
}

/// Path to the daemon's latest-only crash record (Story 12.1b AC-12-1b-5).
/// `{workspace}/.rustain/daemon-crash.json` — single source of truth, mirrors the
/// AC-12-1a-8 path-helper rule (no inline `join("daemon-crash.json")` elsewhere).
/// Overwritten atomically on each crash; `daemon status` reads exactly this path.
pub fn daemon_crash_path(workspace: &std::path::Path) -> Result<PathBuf> {
    Ok(rustain_workspace_dir(workspace)?.join("daemon-crash.json"))
}

/// Path to a timestamped daemon backtrace file (Story 12.1b AC-12-1b-5). These are
/// the immutable append-as-new-files forensic trail (capped/rotated by the writer so
/// a crash loop can't fill the disk). Workspace-scoped + daemon-context, distinct
/// from the TUI's `~/.rustain/crash-<ts>.log` ([`crash_log_path`]).
pub fn daemon_crash_log_path(workspace: &std::path::Path, ts: u64) -> Result<PathBuf> {
    Ok(rustain_workspace_dir(workspace)?.join(format!("crash-{ts}.log")))
}

/// Path to the daemon's latest-only "consolidation-due" marker (Story 12.1c AC2).
/// `{workspace}/.rustain/consolidation-queue.json` — queued at a `SessionBoundary`,
/// consumed by a TUI attach (Story 12.2). Overwritten atomically each boundary.
pub fn daemon_consolidation_queue_path(workspace: &std::path::Path) -> Result<PathBuf> {
    Ok(rustain_workspace_dir(workspace)?.join("consolidation-queue.json"))
}

/// Path to the daemon's latest-only MEMORY.md purge audit notice (Story 12.1c AC3).
/// `{workspace}/.rustain/memory-md-purge-notice.json` — the "never silent" audit
/// record for a live file-edit purge, surfaced at the next attach (Story 12.2).
pub fn daemon_purge_notice_path(workspace: &std::path::Path) -> Result<PathBuf> {
    Ok(rustain_workspace_dir(workspace)?.join("memory-md-purge-notice.json"))
}

/// Path to the regenerable A2A transparency export (Story 18.2, AC3).
/// `{workspace}/.rustain/transparency.jsonl`.
///
/// **Not a log.** This file is rendered whole from the room journal on demand
/// and holds no fact that does not live there; nothing in the product ever
/// reads it back. A continuous writer here would be a second source of truth,
/// and the one that drifts is the one nobody is looking at (ADR-17-CC-05).
pub fn transparency_export_path(workspace: &std::path::Path) -> Result<PathBuf> {
    Ok(rustain_workspace_dir(workspace)?.join("transparency.jsonl"))
}

/// Story 19.16g — the local UI preference holding the transparency log's
/// durable seen-through boundary: `{workspace}/.rustain/transparency-seen.json`.
///
/// A pure join: observation never creates it, and nothing reads
/// `transparency.jsonl` back to derive it. A local-operator reminder
/// boundary, not a room event, acknowledgement, receipt, or proof.
pub fn transparency_seen_path(workspace: &std::path::Path) -> PathBuf {
    workspace.join(".rustain").join("transparency-seen.json")
}

/// The dedicated, never-renamed, never-truncated lock serializing
/// read/merge/write of [`transparency_seen_path`] across local clients.
pub fn transparency_seen_lock_path(workspace: &std::path::Path) -> PathBuf {
    workspace.join(".rustain").join("transparency-seen.lock")
}

/// Path to a crash log file with timestamp.
pub fn crash_log_path() -> Result<PathBuf> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Ok(data_dir()?.join(format!("crash-{}.log", timestamp)))
}

/// Path to the latest-only startup panic log (Story 13.7 AC2).
/// `{data_dir}/panic.log` — flat under the data dir (party-mode OQ1, USER-RULED:
/// no `logs/` subdir, consistent with the existing flat layout). Overwritten on
/// each startup panic so the file always reflects the most recent early-init
/// crash. Honors the same `RUSTAIN_DATA_DIR` test override as `data_dir()`.
pub fn panic_log_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("panic.log"))
}

#[cfg(test)]
mod daemon_path_tests {
    use super::*;

    #[test]
    fn pid_path_is_workspace_scoped() {
        let tmp = tempfile::tempdir().unwrap();
        let p = daemon_pid_path(tmp.path()).unwrap();
        assert_eq!(p, tmp.path().join(".rustain").join("daemon.pid"));
        assert!(tmp.path().join(".rustain").is_dir());
    }

    #[test]
    fn workspace_hash_is_stable_and_distinct() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        assert_eq!(workspace_hash(a.path()), workspace_hash(a.path()));
        assert_ne!(workspace_hash(a.path()), workspace_hash(b.path()));
        assert_eq!(workspace_hash(a.path()).len(), 16);
    }

    #[test]
    fn socket_path_lives_under_data_dir_and_is_short() {
        let data = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        // Call the inner helper directly — no env-var mutation needed, so this
        // test is safe under concurrent multi-threaded test execution.
        let sock = daemon_socket_path_inner(data.path(), ws.path()).unwrap();
        assert!(sock.starts_with(data.path().join("daemons")));
        assert!(sock.extension().unwrap() == "sock");
        // AF_UNIX sun_path limit guard (Linux 108) — the whole point of the hash.
        assert!(
            sock.to_string_lossy().len() < 108,
            "socket path must stay under the AF_UNIX limit: {}",
            sock.display()
        );
    }
}

#[cfg(all(test, unix))]
mod create_private_chain_tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn a_missing_chain_is_created_and_an_existing_directory_becomes_owner_only() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("a").join("b").join("conversation");
        create_private_chain(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        create_private_chain(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
    }

    #[test]
    fn a_file_or_a_link_in_the_way_is_refused_and_keeps_its_mode() {
        let base = tempfile::tempdir().unwrap();
        let file = base.path().join("conversation");
        std::fs::write(&file, b"x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(create_private_chain(&file).is_err());
        assert_eq!(mode(&file), 0o644);
        assert!(create_private_chain(&file.join("conversation")).is_err());

        let target = base.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        for (name, to) in [("to-dir", &target), ("to-file", &file)] {
            let link = base.path().join(name);
            std::os::unix::fs::symlink(to, &link).unwrap();
            assert!(create_private_chain(&link).is_err(), "{name}");
        }
        assert_eq!(mode(&target), 0o755);
        assert_eq!(mode(&file), 0o644);
    }
}

#[cfg(test)]
mod startup_panic_path_tests {
    use super::*;
    use serial_test::serial;

    #[cfg(unix)]
    #[test]
    #[serial(rustain_data_dir)]
    fn a_missing_data_directory_chain_is_created_with_the_last_directory_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let data = base.path().join("not").join("yet").join("data");
        // SAFETY: serialized on the data-dir variable, as the neighbouring test.
        unsafe {
            std::env::set_var("RUSTAIN_DATA_DIR", &data);
        }
        let dir = conversation_attempts_dir();
        unsafe {
            std::env::remove_var("RUSTAIN_DATA_DIR");
        }
        let dir = dir.unwrap();
        assert_eq!(dir, data.join("conversation"));
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert!(data.is_dir());
    }

    #[test]
    #[serial(rustain_data_dir)]
    fn panic_log_path_is_data_dir_join_panic_log() {
        let data = tempfile::tempdir().unwrap();
        // SAFETY: single-threaded test; RUSTAIN_DATA_DIR override is the documented
        // test seam consistent with data_dir() / daemon_socket_path tests.
        unsafe {
            std::env::set_var("RUSTAIN_DATA_DIR", data.path());
        }
        let p = panic_log_path().unwrap();
        unsafe {
            std::env::remove_var("RUSTAIN_DATA_DIR");
        }
        assert_eq!(p, data.path().join("panic.log"));
    }
}
