//! `session` CLI subcommand family (Story 13.5a list; 13.5b delete).
//!
//! The shared pure decision-core lives in `rows.rs` so that `list` and future
//! `delete` both agree on ordering/filtering without depending on render code.

use std::path::PathBuf;

use clap::Subcommand;

pub mod delete;
pub mod list;
pub mod rows;
pub mod work_record;

/// Session subcommand actions.
#[derive(Subcommand, Debug, Clone)]
pub enum SessionAction {
    /// List persisted sessions in the current workspace, or across all
    /// registered workspaces with `--all`.
    /// Read-only, offline-safe, and non-billable.
    List {
        /// Machine-readable JSON output instead of human table.
        #[arg(long)]
        json: bool,
        /// Include sessions from every registered workspace.
        #[arg(long)]
        all: bool,
    },
    /// Show a session's durable work records: one per task, with the agent, model, authority,
    /// sandbox, hook results, cost and approval decisions. Read-only. The record is unsigned:
    /// a process with the same user id can delete or cut it.
    WorkRecord {
        /// Session id.
        #[arg(allow_hyphen_values = true)]
        session: String,
        /// Show this task in full instead of listing the session's tasks.
        #[arg(long)]
        task: Option<String>,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Upgrade legacy sessions after all existing writers have been stopped.
    UpgradeStore {
        /// Acknowledge that all session writers are offline.
        #[arg(long, required = true)]
        ack_offline: bool,
    },
    /// Delete persisted sessions.
    ///
    /// This is an irreversible, scriptable destructive operation. The guard can
    /// only detect sessions held by a running daemon; open TUIs/foreground
    /// clients are not detectable. Close any session windows you care about
    /// before deleting.
    Delete {
        /// Session id or unique prefix to delete.
        #[arg(allow_hyphen_values = true)]
        id: Option<String>,
        /// Delete all sessions in the current workspace only.
        #[arg(long, conflicts_with_all = ["all_workspaces", "id"])]
        all: bool,
        /// Delete all sessions across every registered workspace.
        #[arg(long, conflicts_with_all = ["all", "id"])]
        all_workspaces: bool,
        /// Target a specific workspace (only valid with an explicit id).
        #[arg(long, requires = "id")]
        workspace: Option<PathBuf>,
        /// Skip interactive confirmation. Does NOT bypass the in-use guard for
        /// a session a responsive daemon reports as held, nor ambiguous/not-found
        /// resolution.
        #[arg(long)]
        force: bool,
        /// Show what would be deleted without changing any file.
        #[arg(long)]
        dry_run: bool,
        /// Machine-readable JSON output. Requires `--force` (or `--dry-run`) so it
        /// never interleaves an interactive prompt with the JSON envelope.
        #[arg(long)]
        json: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::SessionAction;
    use crate::adapters::cli::commands::{Cli, Command};
    use clap::{Parser, error::ErrorKind};

    #[test]
    fn upgrade_requires_offline_acknowledgement() {
        assert!(Cli::try_parse_from(["rustain", "session", "upgrade-store"]).is_err());
        let cli =
            Cli::try_parse_from(["rustain", "session", "upgrade-store", "--ack-offline"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Session {
                action: SessionAction::UpgradeStore { ack_offline: true }
            })
        ));
    }

    #[test]
    fn story22_1a_ask_effort_parses_every_spelling_and_refuses_the_rest() {
        use crate::domain::models::{Effort, Reasoning};
        for (text, want) in [
            ("default", Reasoning::ModelDefault),
            ("off", Reasoning::Off),
            ("xhigh", Reasoning::Effort(Effort::Xhigh)),
        ] {
            let cli = Cli::try_parse_from(["rustain", "ask", "--effort", text, "hi"]).unwrap();
            assert!(matches!(
                cli.command,
                Some(Command::Ask { effort: Some(got), .. }) if got == want
            ));
        }
        let cli = Cli::try_parse_from(["rustain", "ask", "hi"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Ask { effort: None, .. })
        ));
        let error = Cli::try_parse_from(["rustain", "ask", "--effort", "turbo", "hi"])
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("turbo") && error.contains("minimal, low, medium"),
            "{error}"
        );
    }

    #[test]
    fn hyphen_session_ids_parse_without_losing_flags() {
        for args in [
            vec!["rustain", "--session", "-b123", "ask", "hello"],
            vec!["rustain", "--session=-b123", "ask", "hello"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert_eq!(cli.session.as_deref(), Some("-b123"));
            assert!(matches!(cli.command, Some(Command::Ask { .. })));
        }
        for args in [
            vec!["rustain", "session", "delete", "-b123", "--force"],
            vec!["rustain", "session", "delete", "--force", "-b123"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(
                cli.command,
                Some(Command::Session {
                    action: SessionAction::Delete { id: Some(id), force: true, .. }
                }) if id == "-b123"
            ));
        }
        let cli =
            Cli::try_parse_from(["rustain", "session", "delete", "--all", "--force"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Session {
                action: SessionAction::Delete {
                    id: None,
                    all: true,
                    force: true,
                    ..
                }
            })
        ));
        for args in [
            vec!["rustain", "--session", "-b123", "--unrelated"],
            vec!["rustain", "session", "delete", "-b123", "--unrelated"],
        ] {
            assert_eq!(
                Cli::try_parse_from(args).unwrap_err().kind(),
                ErrorKind::UnknownArgument
            );
        }
    }
}
