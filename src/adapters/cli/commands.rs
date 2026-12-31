use std::num::NonZeroU64;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::adapters::cli::peer::PeerAction;
use crate::adapters::cli::relay::RelayAction;
use crate::adapters::cli::session::SessionAction;
use crate::adapters::cli::team::TeamAction;
use clap::{Parser, Subcommand, ValueEnum};

/// Rustain — terminal-native AI coding agent.
#[derive(Parser, Debug)]
#[command(name = "rustain", version, about)]
pub struct Cli {
    /// Log level override (default: info). Absent → defer to config layers.
    #[arg(long, global = true)]
    pub log_level: Option<String>,

    #[command(subcommand)]
    pub command: Option<Command>,

    /// Start a new session (preserves existing sessions)
    #[arg(long, conflicts_with = "session")]
    pub new: bool,

    /// Resume a specific session by ID
    #[arg(long, allow_hyphen_values = true)]
    pub session: Option<String>,

    /// Override snapshot retention count (default: 100, from config)
    #[arg(long)]
    pub snapshot_retention: Option<usize>,

    /// Override the default model. This has the highest priority of all config layers.
    #[arg(long)]
    pub model: Option<String>,

    /// Path to a workspace-level config file (overrides {workspace}/.rustain/config.toml)
    #[arg(long)]
    pub config_file: Option<PathBuf>,

    /// Override a config value for this invocation only. Dot-paths for nested keys: -c router.threshold_tokens=100000. See available keys: rustain config show --json
    #[arg(short = 'c', long = "set", global = true, value_name = "KEY=VALUE")]
    pub config_override: Vec<String>,
    /// Active profile name. Overrides RUSTAIN_PROFILE env var and active_profile config field. Default: coding.
    #[arg(long, short = 'p', global = true)]
    pub profile: Option<String>,
    /// Override persona adapter for this session. NOT persisted to profile.
    #[arg(long, global = true)]
    pub persona: Option<String>,
    /// Override memory adapter for this session.
    #[arg(long, global = true)]
    pub memory: Option<String>,
    /// Override session adapter for this session (named --session-adapter to avoid collision with --session resume flag).
    #[arg(long, global = true)]
    pub session_adapter: Option<String>,
    /// Override tools adapter for this session.
    #[arg(long, global = true)]
    pub tools: Option<String>,
    /// Override channels adapter for this session.
    #[arg(long, global = true)]
    pub channels: Option<String>,
    /// Override scheduler adapter for this session.
    #[arg(long, global = true)]
    pub scheduler: Option<String>,
    /// Override context adapter for this session.
    #[arg(long, global = true)]
    pub context: Option<String>,
    /// Choose how tools are exposed to the model each turn. Only `"static-full"` is
    /// accepted today (the default).
    #[arg(long, global = true, value_parser = ["static-full"])]
    pub tool_exposure: Option<String>,
    // Skill exposure defaults to "l1-metadata" (ADR-09-02) because skills, unlike tools,
    // gain from a metadata-first listing.
    /// Choose how skills are exposed to the model each turn: `"l1-metadata"` (the
    /// default) or `"static-full"` (lists each skill's full SKILL.md, within the catalog token cap).
    #[arg(long, global = true, value_parser = ["l1-metadata", "static-full"])]
    pub skill_exposure: Option<String>,
    /// Choose the sandbox adapter: `"auto"` (the default: Landlock on Linux when
    /// the kernel supports it), `"landlock"` (required; Linux builds with the
    /// `sandbox` cargo feature only) or `"noop"` (sandbox off).
    #[arg(long, global = true, value_parser = ["auto", "landlock", "noop"])]
    pub sandbox_adapter: Option<String>,
    /// Serve this instance as a loopback-only A2A endpoint. An explicit address
    /// uses `--serve-a2a=127.0.0.1:PORT`; the default is 127.0.0.1:8080.
    #[arg(
        long,
        global = true,
        value_name = "ADDR",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "127.0.0.1:8080"
    )]
    pub serve_a2a: Option<String>,
}

#[derive(clap::Args, Debug, Clone, Copy, Default)]
pub struct AskLimits {
    /// Maximum number of provider calls, including continuations
    #[arg(long, value_name = "CALLS")]
    pub max_turns: Option<NonZeroU64>,
    /// Execution deadline in seconds, starting after prompt and configuration preparation
    #[arg(long, value_name = "SECONDS", value_parser = parse_ask_duration)]
    pub max_duration: Option<Duration>,
    /// Cost ceiling in USD based on observed usage; one call may reach or exceed it
    #[arg(long = "max-cost", value_name = "USD", value_parser = parse_positive_finite)]
    pub max_cost_usd: Option<f64>,
}

fn parse_positive_finite(value: &str) -> Result<f64, &'static str> {
    let error = "expected a finite number greater than zero";
    let number: f64 = value.parse().map_err(|_| error)?;
    if number.is_finite() && number > 0.0 {
        Ok(number)
    } else {
        Err(error)
    }
}

fn parse_ask_duration(value: &str) -> Result<Duration, &'static str> {
    let duration = Duration::try_from_secs_f64(parse_positive_finite(value)?)
        .map_err(|_| "duration is too large")?;
    if duration.is_zero() {
        return Err("duration rounds to zero nanoseconds");
    }
    if Instant::now().checked_add(duration).is_none() {
        return Err("duration is too large for a monotonic deadline");
    }
    Ok(duration)
}
/// Long name of the per-invocation local-trace consent flag. It is read from
/// the parse matches, never stored in `Cli`, config, env or a profile.
pub const RECORD_LOCAL_TRACES: &str = "record-local-traces";

/// Long names of the two flags that join a running `relay pair-local` run
/// (Story 26.2, ADR-26-2-01 Amendment 1). Like the consent flag above they are
/// read from the parse matches and never stored in `Cli`, config, env or a
/// profile; they are valid only together and only before the subcommand.
pub const PAIR_LOCAL_RUN: &str = "pair-local-run";
pub const PAIR_LOCAL_CA_FD: &str = "pair-local-ca-fd";

/// Names of the three flags of `try` that watch a pane of a live run (story 26.7, slice
/// 4b). Like the flags above they are read from the parse matches and never stored in
/// `Cli`; each excludes the room flags and the others, so `try --room --playbook` parses
/// and refuses exactly as before.
pub const TRY_PANE: &str = "pane";
pub const TRY_HQ: &str = "hq";
pub const TRY_SRV: &str = "srv";
/// `try --mode replay|live`: how the control-centre pack is played (story 26.7, slice 4d).
pub const TRY_MODE: &str = "mode";

/// Fixed usage for any `export` argument error; never echoes arguments.
pub const EXPORT_USAGE: &str = "usage: rustain export --session-id ID (--file PATH | --otlp-endpoint HTTPS_ORIGIN)\nrun `rustain export --help` for details";

/// Fixed usage for any `--record-local-traces` misuse; never echoes arguments.
pub const RECORD_USAGE: &str = "usage: rustain --record-local-traces [ask QUERY | acp | daemon start [--foreground]]\nthe flag goes before the subcommand and is not valid with `ask --dry-run`, `daemon attach`, `export` or other commands\nrun `rustain --help` for details";

/// The CLI grammar: the derived `Cli` plus the consent flag, which is added
/// here (a root-only, non-global flag) so it exists only before the subcommand.
pub fn cli_command() -> clap::Command {
    use clap::CommandFactory;
    Cli::command()
        .arg(
            clap::Arg::new(PAIR_LOCAL_RUN)
                .long(PAIR_LOCAL_RUN)
                .value_name("DIR")
                .value_parser(clap::value_parser!(PathBuf))
                .requires(PAIR_LOCAL_CA_FD)
                .help(
                    "LOCAL ONLY: join the running `relay pair-local` run in this directory (needs --pair-local-ca-fd)",
                ),
        )
        .arg(
            clap::Arg::new(PAIR_LOCAL_CA_FD)
                .long(PAIR_LOCAL_CA_FD)
                .value_name("FD")
                .value_parser(clap::value_parser!(i32))
                .requires(PAIR_LOCAL_RUN)
                .help(
                    "LOCAL ONLY: a read-only descriptor of that run's public CA certificate (needs --pair-local-run)",
                ),
        )
        .arg(
        clap::Arg::new(RECORD_LOCAL_TRACES)
            .long(RECORD_LOCAL_TRACES)
            .action(clap::ArgAction::SetTrue)
            .help(
                "Record local provider-operation spans for this run only (timing, outcome and random IDs; no prompt, model or content)",
            )
            .long_help(
                "Record local provider-operation spans for this run only: timing, outcome and random IDs; never prompt, model or content. \
                 Written to <data-dir>/traces/<session-id>.jsonl (private, capped at 1 MiB and 2048 rows per session, 64 sessions) \
                 until you delete them; export with `rustain export`. Lifetime: this process only; a restart without the flag records nothing, \
                 and nothing is persisted or read from config, profile or environment. Valid before `ask QUERY` (not `--dry-run`), `acp`, \
                 `daemon start` and the plain TUI; refused elsewhere.",
            ),
    )
    .mut_subcommand("try", |command| {
        let others = |own: &'static str| {
            ["room", "scene", "playbook", "states", TRY_PANE, TRY_HQ, TRY_SRV, TRY_MODE]
                .into_iter()
                .filter(move |id| *id != own)
                .collect::<Vec<_>>()
        };
        command
            .arg(
                clap::Arg::new(TRY_MODE)
                    .long(TRY_MODE)
                    .value_name("MODE")
                    .value_parser(["replay", "live"])
                    .conflicts_with_all(["room", "playbook", TRY_PANE, TRY_HQ, TRY_SRV])
                    .help(
                        "replay (default): play the scenes on this machine with recorded model \
                         replies; live: print the pages to follow by hand and measure an \
                         observer's record read from standard input",
                    ),
            )
            .arg(
                clap::Arg::new(TRY_PANE)
                    .long(TRY_PANE)
                    .value_name("NAME")
                    .conflicts_with_all(others(TRY_PANE))
                    .help("Watch this actor's terminal of the live run, read-only"),
            )
            .arg(
                clap::Arg::new(TRY_HQ)
                    .long(TRY_HQ)
                    .action(clap::ArgAction::SetTrue)
                    .conflicts_with_all(others(TRY_HQ))
                    .help("Watch the hq terminal of the live run, read-only"),
            )
            .arg(
                clap::Arg::new(TRY_SRV)
                    .long(TRY_SRV)
                    .action(clap::ArgAction::SetTrue)
                    .conflicts_with_all(others(TRY_SRV))
                    .help("Watch the srv terminal of the live run, read-only"),
            )
    })
}

/// A parsed command line plus this invocation's consent.
pub struct ParsedCli {
    pub cli: Cli,
    pub record_local_traces: bool,
    /// `--pair-local-run`, when given (always with `pair_local_ca_fd`).
    pub pair_local_run: Option<PathBuf>,
    /// `--pair-local-ca-fd`, when given (always with `pair_local_run`).
    pub pair_local_ca_fd: Option<i32>,
    /// The pane `try --hq`, `--srv` or `--pane NAME` asked to watch.
    pub try_view: Option<String>,
    /// `try --mode`, when given.
    pub try_mode: Option<crate::adapters::try_pack::TryMode>,
}

/// Why parsing did not yield a command line.
pub enum CliParseFailure {
    /// Ordinary clap outcome (help, version, other errors): the caller calls `exit()`.
    Clap(clap::Error),
    /// A protected `export`/`--record-local-traces` error: print this fixed text
    /// to stderr and exit 2. It never contains any argument.
    Usage(&'static str),
}

/// Parse `args` (including `argv[0]`) without printing or exiting.
pub fn parse_cli_from<I, T>(
    args: I,
    long_version: &'static str,
) -> Result<ParsedCli, CliParseFailure>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString>,
{
    use clap::FromArgMatches;
    let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
    let cmd = cli_command().long_version(long_version);
    let matches = cmd
        .clone()
        .try_get_matches_from(&args)
        .map_err(|e| protect(&cmd, &args, e))?;
    let cli = Cli::from_arg_matches(&matches).map_err(|e| protect(&cmd, &args, e))?;
    let record_local_traces = matches.get_flag(RECORD_LOCAL_TRACES);
    if record_local_traces && !record_eligible(&cli) {
        return Err(CliParseFailure::Usage(RECORD_USAGE));
    }
    if cli.serve_a2a.is_some() && matches!(cli.command, Some(Command::Export { .. })) {
        // Export never serves; refuse with the fixed usage, echoing nothing.
        return Err(CliParseFailure::Usage(EXPORT_USAGE));
    }
    Ok(ParsedCli {
        cli,
        record_local_traces,
        pair_local_run: matches.get_one::<PathBuf>(PAIR_LOCAL_RUN).cloned(),
        pair_local_ca_fd: matches.get_one::<i32>(PAIR_LOCAL_CA_FD).copied(),
        try_view: matches.subcommand_matches("try").and_then(|matches| {
            if matches.get_flag(TRY_HQ) {
                Some("hq".to_owned())
            } else if matches.get_flag(TRY_SRV) {
                Some("srv".to_owned())
            } else {
                matches.get_one::<String>(TRY_PANE).cloned()
            }
        }),
        try_mode: matches
            .subcommand_matches("try")
            .and_then(|matches| matches.get_one::<String>(TRY_MODE))
            .and_then(|mode| crate::adapters::try_pack::TryMode::parse(mode)),
    })
}

/// Commands that may carry consent: the plain TUI, `ask` (not `--dry-run`),
/// `acp`, and `daemon start` plus its internal child. Standalone `--serve-a2a`
/// has no turn path, so it is refused too.
fn record_eligible(cli: &Cli) -> bool {
    match &cli.command {
        None => cli.serve_a2a.is_none(),
        Some(Command::Ask { dry_run, .. }) => !dry_run,
        Some(Command::Acp { .. }) => true,
        Some(Command::Daemon {
            action: DaemonAction::Start { .. } | DaemonAction::Run,
        }) => true,
        Some(_) => false,
    }
}

fn protect(
    cmd: &clap::Command,
    args: &[std::ffi::OsString],
    error: clap::Error,
) -> CliParseFailure {
    if !error.use_stderr() {
        return CliParseFailure::Clap(error);
    }
    if invokes_export(cmd, args) {
        CliParseFailure::Usage(EXPORT_USAGE)
    } else if mentions_record_flag(args) {
        CliParseFailure::Usage(RECORD_USAGE)
    } else {
        CliParseFailure::Clap(error)
    }
}

fn mentions_record_flag(args: &[std::ffi::OsString]) -> bool {
    let needle = format!("--{RECORD_LOCAL_TRACES}");
    args.iter()
        .skip(1)
        .take_while(|arg| arg.as_encoded_bytes() != b"--")
        .any(|arg| arg.as_encoded_bytes().starts_with(needle.as_bytes()))
}

/// Whether the first subcommand token (after root options and their values) is `export`.
fn invokes_export(cmd: &clap::Command, args: &[std::ffi::OsString]) -> bool {
    let mut built = cmd.clone();
    built.build();
    let takes_next = |arg: Option<&clap::Arg>| {
        arg.is_some_and(|arg| {
            !arg.is_require_equals_set()
                && arg.get_num_args().is_some_and(|range| range.takes_values())
        })
    };
    let mut tokens = args.iter().skip(1);
    while let Some(token) = tokens.next() {
        let bytes = token.as_encoded_bytes();
        if bytes == b"--" {
            return false;
        }
        if let Some(long) = bytes.strip_prefix(b"--") {
            if long.contains(&b'=') {
                continue;
            }
            let arg = built
                .get_arguments()
                .find(|arg| arg.get_long().is_some_and(|name| name.as_bytes() == long));
            if takes_next(arg) {
                tokens.next();
            }
        } else if bytes.len() == 2 && bytes[0] == b'-' {
            let arg = built.get_arguments().find(|arg| {
                arg.get_short()
                    .is_some_and(|short| short as u32 == bytes[1] as u32)
            });
            if takes_next(arg) {
                tokens.next();
            }
        } else if !bytes.starts_with(b"-") {
            if bytes == b"export" {
                return true;
            }
            // A known subcommand other than `export` ends the scan; any other
            // bare token is the value of an unknown root option, so keep going.
            let is_subcommand = token
                .to_str()
                .is_some_and(|name| built.find_subcommand(name).is_some());
            if is_subcommand {
                return false;
            }
        }
    }
    false
}

#[derive(Subcommand, Debug, Clone)]
pub enum Command {
    /// Initialize rustain configuration
    Init,
    /// Check setup health and diagnose problems
    Doctor {
        /// Show detailed terminal diagnostics
        #[arg(long)]
        terminal: bool,
        /// Run adapter conformance smoke-checks
        #[arg(long)]
        adapters: bool,
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Authorize and use an approved loopback MCP server (OAuth; loopback-only)
    #[cfg(feature = "mcp-oauth")]
    McpOauth {
        #[command(subcommand)]
        action: McpOauthAction,
    },
    /// Import conversation history from another tool
    Migrate {
        /// Source tool identifier (only "claude-code" supported in v1)
        #[arg(long)]
        from: String,
        /// Override the source session directory
        #[arg(long)]
        path: Option<PathBuf>,
        /// Import all discovered sessions without prompting
        #[arg(long, short, conflicts_with = "select")]
        yes: bool,
        /// Interactive per-session selection
        #[arg(long, short, conflicts_with = "yes")]
        select: bool,
        /// Discover and print the candidate list without writing anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Fetch the latest models from providers and update models_variants.json
    UpdateCatalog {
        /// Output path for the updated catalog JSON (default: ./models_variants.json)
        #[arg(long, short)]
        output: Option<PathBuf>,
        /// Only update specific provider IDs (e.g., "openai", "deepseek")
        #[arg(long)]
        provider: Vec<String>,
    },
    /// Configuration management commands
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Profile management commands (list, show, create, edit, switch, validate)
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Inspect the merged BM25 capability index (developer tool, not for everyday use)
    #[cfg(feature = "meta-search")]
    Catalog {
        #[command(subcommand)]
        action: CatalogAction,
    },
    /// Run rustain as a background daemon (start, stop, status).
    /// Unix only: Linux and macOS are supported; Windows daemon support (named
    /// pipes) is not available yet.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Run rustain as an Agent Client Protocol server over stdio.
    Acp {
        /// Client compatibility profile. R1 profiles are behavior-identical; `auto` inspects initialize.clientInfo for future decoration hooks.
        #[arg(long, value_enum, default_value_t = AcpClientProfile::Auto)]
        client: AcpClientProfile,
    },

    /// Run a one-shot query and print the assistant's response to stdout.
    /// Non-interactive: no TUI launched. Composable with pipes and scripts.
    ///
    /// Limits are optional and independent. They do not roll back side effects.
    /// Exit codes: 0 for success, 1 for a limit stop or execution error, 2 for invalid arguments.
    Ask {
        /// The query to send to the LLM
        query: String,
        /// Attach file(s) as context (repeatable; read OS-permission-bound, no workspace check)
        #[arg(long)]
        file: Vec<PathBuf>,
        /// Auto-approve all tool calls (blocklist still enforced)
        #[arg(long)]
        yolo: bool,
        /// Print only the final assistant text block; quiet stderr
        #[arg(long)]
        final_message_only: bool,
        /// Output format for the rendered response
        #[arg(long, value_parser = ["text", "json", "stream-json"], default_value = "text")]
        output_format: String,
        /// Dry-run plan mode: generate a plan without executing state-mutating tools.
        /// No session state is written. Conflicts with --yolo (opposite permission posture).
        #[arg(long, conflicts_with = "yolo")]
        dry_run: bool,
        /// Reasoning effort for this run, overriding config `effort`:
        /// default, off, minimal, low, medium, high, xhigh or max
        #[arg(long, value_name = "EFFORT")]
        effort: Option<crate::domain::models::Reasoning>,
        #[command(flatten)]
        limits: AskLimits,
    },
    /// Export one session's recorded usage and local provider spans, on request.
    /// Writes a new private file or posts to your own HTTPS OTLP collector.
    /// Reads only that session's usage ledger and trace file; sends no content.
    ///
    /// Exit codes: 0 for success (counts only), 1 for a runtime failure, 2 for invalid arguments.
    #[command(group(
        clap::ArgGroup::new("destination")
            .required(true)
            .multiple(false)
            .args(["file", "otlp_endpoint"])
    ))]
    Export {
        /// The one session to export (the id `ask` reports)
        #[arg(long, value_name = "ID", allow_hyphen_values = true)]
        session_id: String,
        /// New private file to write; must not exist
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// HTTPS origin of an OTLP/HTTP collector (host and optional port only)
        #[arg(long, value_name = "HTTPS_ORIGIN")]
        otlp_endpoint: Option<String>,
    },
    /// Check for updates or update rustain to the latest version.
    /// Verifies cryptographic signatures and checksums before replacing the binary.
    Update {
        /// Check for updates without downloading or replacing (script-safe; exit 0 always).
        #[arg(long)]
        check: bool,
        /// Output format for --check results
        #[arg(long, value_parser = ["text", "json"], default_value = "text")]
        output_format: String,
    },
    /// Generate a shell completion script and print it to stdout.
    /// Pipe into your shell config, e.g. `rustain completions bash > ~/.local/share/bash-completion/completions/rustain`.
    /// Completions reflect the subcommands compiled into THIS binary — re-run after upgrading.
    Completions {
        /// Target shell. bash/zsh/fish/powershell are supported; others
        /// that clap_complete knows (e.g. elvish) also work but are unadvertised.
        #[arg(value_enum)]
        shell: clap_complete::aot::Shell,
        /// Program name to embed in the script (default: "rustain").
        /// Override for packaging where the installed binary is invoked under a different name.
        #[arg(long)]
        bin_name: Option<String>,
    },
    /// Manage provider authentication credentials.
    /// `auth login` validates and stores API keys; env vars remain highest-priority.
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// List and manage conversation sessions.
    /// `session list` shows persisted sessions; `session delete` removes them.
    /// The delete guard can detect a daemon-held session, but open TUIs cannot
    /// be detected — close any session windows you care about first.
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// List the live rustain sessions of this account on this machine.
    /// `sessions list` shows daemons started with `RUSTAIN_LOCAL_SESSIONS=1`
    /// as an opaque selector and `busy` or `idle`. It is distinct from
    /// `session list` (saved conversations) and is read-only.
    Sessions {
        #[command(subcommand)]
        action: crate::adapters::cli::sessions::SessionsAction,
    },
    /// Inspect A2A team activity, manage consent, or send through the daemon.
    /// `team log`, `team status`, and `team untrust` operate offline on the
    /// durable room journal. `team send` requires a running daemon and its
    /// free write lock; the daemon owns A2A egress and the send journal.
    Team {
        #[command(subcommand)]
        action: TeamAction,
    },
    /// Control which peers may reach this host over the QUIC transport.
    ///
    /// `peer invite` mints a ticket, `peer add` imports one after a fingerprint
    /// confirm, `peer list` and `peer show` read the effective list (your roster
    /// and the pairings, each labelled with its source), and `peer revoke` removes
    /// a peer from both. All of them read and write only `.rustain/p2p.json` and
    /// its pairing siblings — never the independent `.rustain/a2a.json` HTTP
    /// allowlist. Offline-safe and non-billable; `peer add` additionally needs an
    /// interactive terminal.
    Peer {
        #[command(subcommand)]
        action: PeerAction,
    },
    /// Run the relay this host offers to its peers.
    ///
    /// `relay serve` binds the relay `rustain relay serve` names and prints the
    /// URL peers add to their own `.rustain/relay.json`;
    /// `relay serve --print-service-unit` renders a systemd unit for those same
    /// flags and exits without binding anything. Needs a build with the
    /// `relay-server` feature to serve; the unit renders in any build.
    Relay {
        #[command(subcommand)]
        action: RelayAction,
    },
    /// Pair this server with a control centre in one exchange.
    ///
    /// Makes a single-use link (printed on this terminal only, valid for ten
    /// minutes), waits for the control centre to read it, shows three words, and
    /// asks you whether they match what the other operator sees. Nothing is
    /// trusted until you both say yes. Needs an interactive terminal, a relay named
    /// in `.rustain/relay.json` that delegates this server, and a running
    /// `rustain daemon` to carry the paired route.
    Pair {
        /// Print this server's public endpoint ID (64 hex characters, not a secret)
        /// and exit: the value an operator delegates as `--issuer` when deploying a
        /// relay's pairing service. Makes no link and needs no terminal.
        #[arg(long)]
        id: bool,
    },
    /// Try the control-centre scenes, or the shared-room scenes.
    ///
    /// `try` plays the control-centre scenes on this machine: two isolated rustains and a
    /// closed relay, with recorded model replies, no provider key, no account and none of
    /// your own configuration. Open the windows it names (`try --hq`, `try --srv`) and it
    /// plays; every scene ends with one line saying what it proved, and the exit code is
    /// non-zero if one did not hold. `--scene N` plays that scene and the scenes it needs
    /// first. `try --mode live` prints the pages to follow by hand with your own provider
    /// and measures an observer's record read from standard input.
    ///
    /// `try --room` replays the room scenes (9, and 15 which needs 9) the same way: one rustain
    /// per actor on this machine, each on a terminal of its own, a console, and no provider
    /// key. Each actor starts with rooms off and the scenes turn them on. Open the windows it
    /// names (`try --pane dev`, `--pane test`, `--pane docs`, `--pane console`; design opens
    /// at scene 15). `--scene N` plays that scene and the scenes it needs first.
    ///
    /// `try --room --states` shows the four states of a room that outlives its creator (a
    /// co-operator acting, unattended, a successor, an archive) and replays the one whose key
    /// you press, in the same windows. It only starts a state and judges nothing.
    ///
    /// `try --room --playbook` prints what each room scene asks you to do by hand, what you
    /// should see and what it proves, then exits. It starts nothing and needs no key,
    /// network or terminal multiplexer.
    Try {
        /// Use the room scenes
        #[arg(long)]
        room: bool,
        /// Play only this scene and the scenes it needs first
        #[arg(long, value_name = "N")]
        scene: Option<u8>,
        /// Print the playbook page and exit instead of replaying
        #[arg(long, requires = "room")]
        playbook: bool,
        /// Show the four room states and replay the one whose key (1 to 4) you press
        #[arg(long, requires = "room", conflicts_with_all = ["scene", "playbook"])]
        states: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AcpClientProfile {
    Auto,
    Standard,
    Zed,
}

/// Explicit login engine; omitted values use the provider's interactive picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AuthLoginMethod {
    Oauth,
    ApiKey,
    Device,
}

/// `rustain mcp-oauth` actions (Story 23.11; explicit foreground actions only).
#[cfg(feature = "mcp-oauth")]
#[derive(Subcommand, Debug, Clone)]
pub enum McpOauthAction {
    /// Authorize an operator-approved server (interactive terminal only)
    Login {
        /// Server id from the active profile
        server: String,
    },
    /// Show per-server authorization status (no network request)
    Status {
        /// Limit to one server id
        server: Option<String>,
    },
    /// Print the digest of a server's profile entry for the operator's approval
    Digest {
        /// Server id from the active profile
        server: String,
    },
    /// Connect with the selected credential and optionally call one tool
    Probe {
        /// Server id from the active profile
        server: String,
        /// A tool to call after connecting
        #[arg(long)]
        call: Option<String>,
        /// JSON object of tool arguments
        #[arg(long)]
        arguments: Option<String>,
    },
}

/// Auth subcommand actions: login, status, list, logout, accounts, use.
#[derive(Subcommand, Debug, Clone)]
pub enum AuthAction {
    /// Configure API credentials for an AI provider via interactive masked entry
    /// with pre-storage validation.
    Login {
        /// Provider id (e.g. "anthropic", "openai", "ollama").
        provider: String,
        /// Select a login engine without an interactive picker.
        #[arg(long, value_enum)]
        method: Option<AuthLoginMethod>,
        /// Machine-readable JSON output instead of human text.
        #[arg(long)]
        json: bool,
    },
    /// Report configured provider credential status without network validation.
    Status {
        /// Machine-readable JSON output instead of human text.
        #[arg(long)]
        json: bool,
    },
    /// List all supported providers with auth methods, configured status,
    /// and signup URLs.
    List {
        /// Machine-readable JSON output instead of human text.
        #[arg(long)]
        json: bool,
    },
    /// Remove persisted credentials for a provider, leaving environment intact:
    /// every row, or with `--id` exactly one account (see `auth accounts`).
    Logout {
        provider: String,
        /// The stored account to remove; other accounts stay.
        #[arg(long)]
        id: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// List the stored accounts of one provider (or of every provider with
    /// stored rows), the active account and the source a request would use.
    Accounts {
        provider: Option<String>,
        /// Machine-readable JSON output instead of human text.
        #[arg(long)]
        json: bool,
    },
    /// Make one stored account the provider's active credential.
    Use {
        provider: String,
        /// The stored account id from `auth accounts`.
        #[arg(long)]
        id: u64,
        /// Machine-readable JSON output instead of human text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum DaemonAction {
    /// Start a background (detached) daemon for this workspace.
    Start {
        /// Run the lifecycle loop in the foreground (do not detach). Useful for
        /// `systemd`/`launchd` supervision and debugging.
        #[arg(long)]
        foreground: bool,
    },
    /// Gracefully stop the running daemon for this workspace.
    Stop,
    /// Print a status snapshot for this workspace's daemon.
    Status {
        /// Output as JSON for scripting.
        #[arg(long)]
        json: bool,
    },
    /// Install a service-manager unit (systemd on Linux, launchd on macOS) so the
    /// daemon is supervised and restarts automatically after a crash.
    Install {
        /// Render the unit/plist to stdout only — no filesystem write (for
        /// inspection / piping).
        #[arg(long)]
        print: bool,
        /// Install to the system location (`/etc/systemd/system`, writes `User=`,
        /// needs root) instead of the default per-user scope.
        #[arg(long)]
        system: bool,
    },
    /// Remove the service-manager unit for this workspace (idempotent — a missing
    /// file is not an error). Touches no daemon runtime state.
    Uninstall {
        /// Match the `--system` scope used at install time.
        #[arg(long)]
        system: bool,
    },
    /// Attach an interactive client to the running daemon over its Unix socket.
    /// The default is the rich multi-channel TUI: unified scrollback with dimmed
    /// channel prefixes, history, read-only multi-attach, and `Ctrl+X d` (or
    /// `/detach`) to detach (the daemon and any in-flight turn keep running).
    /// `--plain` selects the line-based client for scripting.
    Attach {
        /// Use the minimal line-based stdin/stdout client instead of the rich TUI
        /// (scripting / non-TTY contexts).
        #[arg(long)]
        plain: bool,
    },
    /// INTERNAL — the detached child entrypoint (re-exec target of `start`).
    /// Hidden because it is not a user verb: `start` re-execs the current binary
    /// with this action after `setsid`-detaching. Running it by hand runs the
    /// daemon lifecycle loop in the foreground without writing the readiness
    /// handshake the parent `start` expects.
    #[command(name = "__run", hide = true)]
    Run,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ConfigAction {
    /// Reload configuration in the running TUI
    Reload,
    /// Display the fully-resolved configuration
    Show {
        /// Machine-readable JSON output instead of TOML
        #[arg(long)]
        json: bool,
    },
    /// Open the active config file in $EDITOR
    Edit {
        /// Edit the user-global config (~/.config/rustain/config.toml) instead of workspace
        #[arg(long)]
        global: bool,
    },
    /// Show config file locations and their precedence order
    Path {
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
    /// Validate configuration without launching the TUI
    Validate {
        /// Machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ProfileAction {
    /// List all available profiles
    List {
        /// Output as JSON for scripting
        #[arg(long)]
        json: bool,
    },
    /// Show full resolved profile configuration
    Show {
        /// Profile name
        name: String,
        /// Output as JSON
        #[arg(long, conflicts_with = "toml_out")]
        json: bool,
        /// Output as flat shareable TOML
        #[arg(long = "toml", conflicts_with = "json")]
        toml_out: bool,
    },
    /// Interactive profile builder
    Create {
        /// Pre-populate name (skips name prompt)
        #[arg(long)]
        name: Option<String>,
        /// Pre-populate extends parent
        #[arg(long)]
        extends: Option<String>,
        /// Copy adapter selections from an existing profile
        #[arg(long)]
        from: Option<String>,
    },
    /// Open profile TOML in $EDITOR
    Edit {
        /// Profile name
        name: String,
        /// Skip post-save validation
        #[arg(long)]
        no_validate: bool,
    },
    /// Switch the active profile (the TUI must be running)
    Switch {
        /// Target profile name
        name: String,
        /// Launch a new rustain TUI with this profile (instead of in-place switch)
        #[arg(long)]
        start: bool,
    },
    /// Validate profile configuration
    Validate {
        /// Profile name (omit with --all to validate all known profiles)
        name: Option<String>,
        /// Validate every profile in the registry
        #[arg(long, conflicts_with = "name")]
        all: bool,
        /// Output as JSON for CI scripting
        #[arg(long)]
        json: bool,
    },
    /// Export profile as shareable flat TOML
    Export {
        /// Profile name
        name: String,
        /// Output path (use `-` for stdout; default stdout)
        #[arg(long, short)]
        output: Option<String>,
    },
    /// Import profile TOML from a local path
    Import {
        /// Source path (use `-` to read TOML from stdin)
        path: String,
        /// Override the profile's destination name
        #[arg(long)]
        name: Option<String>,
        /// Overwrite existing profile without prompting
        #[arg(long)]
        force: bool,
    },
    /// Install a profile from a public git repository (gh:user/repo) or a local path
    ///
    /// A `gh:` spec is fetched over HTTPS into `profiles/community/`; anything else is
    /// treated as a local file and delegated to `import`, landing in `profiles/`.
    /// Unlike `import`, `install` REFUSES a name that shadows a built-in profile:
    /// `import` means "load my file", `install` means "take someone else's", and
    /// silently replacing the default profile with a stranger's TOML is the mistake
    /// the guard exists to stop.
    Install {
        /// Source spec: gh:user/profile-name (optionally with a /path/to/profile.toml suffix), or a local file path
        spec: String,
        /// Override the installed profile's name (rewrites name = field)
        #[arg(long)]
        name: Option<String>,
        /// Overwrite existing community profile without prompting
        #[arg(long)]
        force: bool,
        /// Fail on AdapterFeatureGated instead of auto-flipping to preview = true
        #[arg(long)]
        strict_features: bool,
    },
}

#[cfg(feature = "meta-search")]
#[derive(Subcommand, Debug, Clone)]
pub enum CatalogAction {
    /// List all indexed capabilities (developer/CI tool)
    List {
        #[arg(long, value_parser = ["tool", "skill", "any"], default_value = "any")]
        kind: String,
        #[arg(long)]
        json: bool,
        /// Connect to MCP servers and include their tools (slower; default off)
        #[arg(long)]
        with_mcp: bool,
    },
    /// Print full profile of a single capability (developer/CI tool)
    Explain {
        /// DocKey in display form (tool::<name> or skill::<name>); optional provider prefix: tool::<provider>:<name>
        doc_key: String,
    },
    /// Print index health metrics for CI consumption (developer/CI tool)
    Stats {
        #[arg(long)]
        json: bool,
    },
    /// Dry-run a query against the index — exact SearchHit payload the LLM would receive (developer/CI tool)
    Search {
        /// Query string (must be non-empty)
        query: String,
        #[arg(long, value_parser = ["tool", "skill", "any"], default_value = "any")]
        kind: String,
        /// Top-K result count (1..=20)
        #[arg(long, default_value = "5")]
        top_k: usize,
        #[arg(long)]
        json: bool,
        /// Disable matched_terms (LLM-prod-parity mode)
        #[arg(long)]
        no_matched_terms: bool,
    },
}
