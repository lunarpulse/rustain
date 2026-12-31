//! `team` CLI subcommand family (Story 18.2, AC6 / FR95).
//!
//! `rustain team log` is the headless face of the `Ctrl+X, L` panel and
//! `/team log`. All three render the output of **one** fold
//! ([`crate::domain::services::transparency::fold_transparency`]); the rows
//! are constructed in `rows.rs`, which delegates to the same domain core the
//! TUI uses. Divergence between the faces is the defect this shape prevents,
//! and `tests/conformance_transparency.rs` asserts they agree.
//!
//! `status` reads standing sender consent and `untrust` revokes it through
//! the same durable journal and core as the TUI, without a daemon or provider.
//! Standing trust is granted only from a sender's consent card.
//!
//! `send` is a one-shot trusted-local writer client of the running daemon's
//! TeamSend frame; the daemon owns A2A egress and the send journal.

use clap::Subcommand;

pub mod log;
pub mod rows;
pub mod send;

/// `team` subcommand actions. Declared beside its handlers, mirroring
/// `cli/session/mod.rs`.
#[derive(Subcommand, Debug, Clone)]
pub enum TeamAction {
    /// Send through the running daemon's A2A runtime (requires the write lock).
    Send(send::SendArgs),
    /// Show the A2A transparency log for this workspace.
    ///
    /// Read-only, offline-safe, non-billable: it folds the durable room
    /// journal and prints the result. It never reads
    /// `.rustain/transparency.jsonl` — that file is a regenerable export of
    /// this same fold, not a source of truth.
    Log {
        /// Filter rows. Grammar: `direction=inbound|outbound|unknown`,
        /// `kind=accepted|refused|awaiting-approval|status-query|unknown`,
        /// `peer=<substring>`, or a bare substring. Terms are ANDed.
        #[arg(long)]
        filter: Option<String>,
        /// Machine-readable JSON output — one object per line.
        #[arg(long)]
        json: bool,
        /// Also (re)generate `{workspace}/.rustain/transparency.jsonl`.
        /// Rendered whole from the journal, never appended.
        #[arg(long)]
        export: bool,
    },
    /// Show this workspace's effective interaction policy and standing sender consent.
    ///
    /// Offline and read-only; no daemon or provider is needed.
    Status,
    /// Revoke a sender's standing consent in this workspace's durable room journal, and
    /// withdraw the conversation consent given with `t` at that peer's pairing.
    ///
    /// Offline; a running daemon applies the revoke on the next message it receives or status read.
    Untrust {
        /// Roster alias with a pinned key, a pairing's alias (`agent-<8 hex>`), or a full PeerId.
        target: String,
    },
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::adapters::cli::commands::{Cli, Command};

    #[test]
    fn consent_verbs_and_send_parse_but_grant_stays_absent() {
        assert!(Cli::try_parse_from(["rustain", "team", "status"]).is_ok());
        let cli = Cli::try_parse_from(["rustain", "team", "untrust", "alice"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Team { action: super::TeamAction::Untrust { target } })
                if target == "alice"
        ));
        assert!(Cli::try_parse_from(["rustain", "team", "untrust"]).is_err());
        let cli = Cli::try_parse_from(["rustain", "team", "send", "a", "b"]).unwrap();
        assert!(
            matches!(cli.command, Some(Command::Team { action: super::TeamAction::Send(args) }) if args.values == ["a", "b"])
        );
        assert_eq!(
            Cli::try_parse_from(["rustain", "team", "trust"])
                .unwrap_err()
                .kind(),
            clap::error::ErrorKind::InvalidSubcommand
        );
    }
}
