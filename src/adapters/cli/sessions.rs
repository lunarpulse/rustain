//! `rustain sessions` — the live, same-user session directory (Story 27.1).
//!
//! Plural `sessions` reads the account's registry of *running* opted-in daemons
//! and asks each for its busy/idle state. It is a different surface from the
//! singular `session list`, which reads saved conversations and is unchanged.
//! Offline-safe, non-billable and read-only: it never creates the registry,
//! sends a message, wakes a session or calls a provider.

use std::io::Write;

use clap::Subcommand;

/// `sessions` subcommands.
#[derive(Subcommand, Debug, Clone)]
pub enum SessionsAction {
    /// List the live rustain sessions of this account on this machine.
    ///
    /// Shows an opaque selector and `busy` or `idle` for each daemon started with
    /// `RUSTAIN_LOCAL_SESSIONS=1`; nothing else. An incomplete listing exits 1.
    List {
        /// Machine-readable JSON output instead of one line per session.
        #[arg(long)]
        json: bool,
    },
}

/// Run `sessions list`; returns the process exit code. Rows go to `out`, every
/// diagnostic to `err`.
#[cfg(target_os = "linux")]
pub async fn run_list(
    json: bool,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> i32 {
    use crate::adapters::local_sessions::{lister, registry};

    let base = match registry::base_path() {
        Ok(base) => base,
        Err(error) => {
            let _ = writeln!(err, "rustain sessions: {error}");
            return 1;
        }
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    match lister::list(&base, None, &cancel).await {
        Ok(listing) => {
            let mut text = if json {
                lister::render_json(&listing)
            } else {
                lister::render_text(&listing)
            };
            if json {
                text.push('\n');
            }
            let _ = out.write_all(text.as_bytes());
            let _ = out.flush();
            match lister::incomplete_notice(&listing) {
                Some(notice) => {
                    let _ = writeln!(err, "rustain sessions: {notice}");
                    1
                }
                None => 0,
            }
        }
        Err(refusal) => {
            let _ = writeln!(
                err,
                "rustain sessions: the live-session directory is not safe to read \
                 ({refusal}); it must be owned by you with mode 0700, hold no links \
                 and grant no ACL access"
            );
            1
        }
    }
}

/// Everywhere else the directory cannot be authenticated, so it is not offered.
#[cfg(not(target_os = "linux"))]
pub async fn run_list(
    _json: bool,
    _out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> i32 {
    let _ = writeln!(
        err,
        "rustain sessions: {}",
        crate::adapters::local_sessions::UNSUPPORTED
    );
    1
}
