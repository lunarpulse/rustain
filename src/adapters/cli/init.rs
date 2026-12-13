use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use futures::future::BoxFuture;

use crate::adapters::cli::init_channel::{self, ChannelFeatures, ChannelOutcome};
use crate::domain::errors::DomainError;
use crate::domain::models::AppConfig;
use crate::domain::ports::AuthStorePort;
use crate::infrastructure::paths;

/// The no-terminal refusal. It names no flag: init has no non-interactive
/// mode; automation writes configuration and profile TOML directly (C-12).
const NOT_A_TERMINAL: &str = "rustain init requires an interactive terminal. Without one, write config.toml and profile TOML files directly (see docs/profiles.md) and set channel tokens in the daemon's environment.";

/// Entry point for the `rustain init` wizard.
///
/// Runs in standard terminal mode (NOT ratatui). Uses println!/print! for output
/// and std::io::stdin() for input. The wizard itself never constructs a
/// provider or sets up the terminal; its last, opt-in step is the CLI sign-in
/// (`rustain auth login`), whose offline behaviour is that command's. `reload`
/// is the startup configuration loader. `requested_profile` is startup's
/// profile name (`--profile` → `RUSTAIN_PROFILE` → stored `active_profile` →
/// `coding`), the one the Messaging channel step edits.
/// Returned (after the channel step, before any credential prompt) when the selected or
/// default profile does not resolve strictly: init never offers to sign in then.
pub const PROFILE_UNRESOLVED: &str = "The selected profile could not be resolved; sign-in was not \
     offered. Fix the profile, then run init again.";

pub async fn run_init(
    requested_profile: &str,
    sign_in_allowed: bool,
    reload: &dyn Fn() -> std::result::Result<AppConfig, DomainError>,
) -> Result<()> {
    run_init_with_paths(None, None, requested_profile, sign_in_allowed, reload).await
}

/// Testable init implementation that accepts optional path overrides.
pub async fn run_init_with_paths(
    config_dir_override: Option<PathBuf>,
    workspace_override: Option<PathBuf>,
    requested_profile: &str,
    sign_in_allowed: bool,
    reload: &dyn Fn() -> std::result::Result<AppConfig, DomainError>,
) -> Result<()> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        anyhow::bail!(NOT_A_TERMINAL);
    }
    {
        // Released before the sign-in step: its reads go through the CLI's
        // one terminal-input owner, which shares this buffered stdin.
        let stdout = std::io::stdout();
        // Story C-12 (AC1): a redirected stdout skips only the channel step.
        let channel = ChannelSetup {
            requested: requested_profile,
            features: ChannelFeatures::compiled(),
            prompts: stdout.is_terminal(),
        };
        let mut input = stdin.lock();
        let mut output = stdout.lock();
        run_init_with_io(
            config_dir_override,
            workspace_override,
            true,
            find_api_key_var(),
            &channel,
            &mut input,
            &mut output,
        )?;
    }
    if !sign_in_allowed {
        anyhow::bail!(PROFILE_UNRESOLVED);
    }
    let tty = TtyFlags {
        stdin: true,
        stdout: std::io::stdout().is_terminal(),
        stderr: std::io::stderr().is_terminal(),
    };
    let store: Arc<dyn AuthStorePort> = Arc::new(crate::adapters::auth_store::FileAuthStore::new());
    run_sign_in_step(
        tty,
        reload,
        &store,
        &mut PumpLines,
        &mut std::io::stdout(),
        &CliSignIn {
            store: store.clone(),
        },
    )
    .await
}

/// The Messaging channel step's inputs (Story C-12).
struct ChannelSetup<'a> {
    /// Startup's requested profile name, resolved before init writes anything.
    requested: &'a str,
    features: ChannelFeatures,
    /// Stdout is a terminal; otherwise the step is skipped without reading.
    prompts: bool,
}

/// Which standard streams are terminals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtyFlags {
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
}

/// The sign-in step's answers; `None` is end of input or Ctrl+C.
pub trait LineSource {
    fn next_line(&mut self) -> BoxFuture<'_, Option<String>>;
}

/// Production answers: the CLI's terminal-input owner, raced with Ctrl+C.
struct PumpLines;

impl LineSource for PumpLines {
    fn next_line(&mut self) -> BoxFuture<'_, Option<String>> {
        Box::pin(async {
            tokio::select! {
                line = crate::adapters::cli::auth::stdin_lines::line() => line,
                _ = tokio::signal::ctrl_c() => None,
            }
        })
    }
}

/// One sign-in of the step, with this pass's configuration.
pub trait InitSignIn {
    fn login<'a>(&'a self, provider: &'a str, app: &'a AppConfig) -> BoxFuture<'a, Result<()>>;
}

/// Production sign-in: exactly `rustain auth login <provider>`.
struct CliSignIn {
    store: Arc<dyn AuthStorePort>,
}

impl InitSignIn for CliSignIn {
    fn login<'a>(&'a self, provider: &'a str, app: &'a AppConfig) -> BoxFuture<'a, Result<()>> {
        Box::pin(crate::adapters::cli::auth::login::login_and_rediscover(
            provider,
            None,
            false,
            &self.store,
            app,
        ))
    }
}

const SIGN_IN_SKIPPED: &str = "Skipping provider sign-in (not an interactive terminal). Run `rustain auth login <provider>` to sign in later.";

/// The opt-in last step of `rustain init`: list the sign-in targets the
/// startup configuration offers, sign in to the chosen one through the CLI
/// login, and list again until Enter, end of input or Ctrl+C. Needs stdin,
/// stdout and stderr on a terminal (the login prompts on stderr).
pub async fn run_sign_in_step(
    tty: TtyFlags,
    reload: &dyn Fn() -> std::result::Result<AppConfig, DomainError>,
    store: &Arc<dyn AuthStorePort>,
    lines: &mut dyn LineSource,
    out: &mut dyn Write,
    sign_in: &dyn InitSignIn,
) -> Result<()> {
    if !(tty.stdin && tty.stdout && tty.stderr) {
        writeln!(out, "{SIGN_IN_SKIPPED}")?;
        return Ok(());
    }
    writeln!(out)?;
    write!(out, "Sign in to a model provider now? [y/n] ")?;
    out.flush()?;
    let answer = lines.next_line().await.unwrap_or_default();
    if !answer.trim().starts_with(['y', 'Y']) {
        return Ok(());
    }
    loop {
        let app = reload()?;
        let targets = crate::adapters::auth::host::login_targets(&app);
        if targets.is_empty() {
            writeln!(out, "No provider to sign in to is enabled.")?;
            return Ok(());
        }
        let (snapshot, store_error) = crate::adapters::cli::auth::snapshot_or_warn(store).await;
        if let Some(error) = &store_error {
            eprintln!("warning: auth.json unreadable; stored credentials ignored: {error}");
        }
        writeln!(out)?;
        for (index, target) in targets.iter().enumerate() {
            let accounts = crate::infrastructure::auth_accounts::describe(
                &snapshot,
                &app,
                &target.id,
                &crate::infrastructure::utils::env_var_trimmed,
            );
            writeln!(
                out,
                "  {}. {} — {}",
                index + 1,
                target.display,
                crate::adapters::auth::host::status_text(&accounts)
            )?;
        }
        let provider = loop {
            write!(out, "Provider [1-{}, Enter to finish]: ", targets.len())?;
            out.flush()?;
            let Some(line) = lines.next_line().await else {
                return Ok(());
            };
            let line = line.trim();
            if line.is_empty() {
                return Ok(());
            }
            match line
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|index| targets.get(index))
            {
                Some(target) => break target.id.clone(),
                None => writeln!(out, "Choose 1-{}, or press Enter to finish.", targets.len())?,
            }
        };
        // A failed login already printed its error once.
        if sign_in.login(&provider, &app).await.is_err() {
            writeln!(out, "Choose another provider or press Enter to finish.")?;
        }
    }
}

fn run_init_with_io<R: BufRead, W: Write>(
    config_dir_override: Option<PathBuf>,
    workspace_override: Option<PathBuf>,
    is_tty: bool,
    api_key_var: Option<&str>,
    channel: &ChannelSetup<'_>,
    input: &mut R,
    output: &mut W,
) -> Result<()> {
    if !is_tty {
        anyhow::bail!(NOT_A_TERMINAL);
    }

    let config_dir = match config_dir_override {
        Some(d) => d,
        None => paths::config_dir()?,
    };
    let workspace = match workspace_override {
        Some(w) => w,
        None => paths::workspace_dir()?,
    };
    let config_toml_path = config_dir.join("config.toml");
    let settings_json_path = workspace.join(".claude").join("settings.json");
    let interaction_policy_path =
        crate::adapters::policy::config::individual_policy_path(&workspace);
    // Story C-12 (AC2): read before anything is written. The stored selection
    // survives the global overwrite below, and the channel target is resolved
    // from the profiles as they are now.
    let stored_profile = read_stored_active_profile(&config_toml_path);
    let channel_target = init_channel::inspect(&config_dir.join("profiles"), channel.requested);
    let config_existed = config_toml_path.exists();
    let settings_existed = settings_json_path.exists();
    let policy_existed = interaction_policy_path.exists();
    let overwrite = !(config_existed || settings_existed || policy_existed)
        || prompt_yes_no("Configuration already exists. Overwrite?", input, output)?;

    let api_key_found = detect_api_key(api_key_var, input, output)?;
    create_directories(&config_dir, &workspace)?;

    if config_existed && !overwrite {
        writeln!(output, "Existing global configuration preserved.")?;
    } else {
        write_config_toml_keeping_profile(&config_toml_path, stored_profile.as_deref())?;
    }
    if settings_existed {
        writeln!(output, "Existing workspace permissions preserved.")?;
    } else {
        write_settings_json(&settings_json_path)?;
    }

    let policy_status = if policy_existed && !overwrite {
        FileWriteStatus::Preserved
    } else {
        let response_mode = prompt_response_mode(input, output)?;
        let urgency = prompt_notification_urgency(input, output)?;
        write_interaction_policy(&interaction_policy_path, response_mode, urgency)?;
        if policy_existed {
            FileWriteStatus::Replaced
        } else {
            FileWriteStatus::Created
        }
    };

    // The overwrite answer above is not channel consent: the step asks its own.
    let channel_outcome = if channel.prompts {
        init_channel::run_channel_step(&channel_target, channel.features, input, output)?
    } else {
        init_channel::skip_without_terminal(&channel_target, output)?
    };

    let sessions =
        match crate::infrastructure::session_store::SessionStoreAddress::resolve(&workspace) {
            Ok(address) => {
                use crate::infrastructure::session_store::SessionStoreStatus;
                match address.lookup() {
                    Ok(SessionStoreStatus::Absent) => format!(
                        "{} (not yet active; init does not create session storage)",
                        address.sessions().display()
                    ),
                    Ok(SessionStoreStatus::Active) => {
                        format!("{} (active)", address.sessions().display())
                    }
                    Ok(SessionStoreStatus::LegacyOnly) => format!(
                        "{} (legacy sessions require explicit upgrade; run `rustain doctor`)",
                        address.sessions().display()
                    ),
                    Err(error) => session_store_diagnostic(error),
                }
            }
            Err(error) => session_store_diagnostic(error),
        };
    display_summary(
        &config_toml_path,
        &settings_json_path,
        &interaction_policy_path,
        policy_status,
        &sessions,
        api_key_found,
        &channel_outcome,
        output,
    )?;
    Ok(())
}

fn session_store_diagnostic(error: anyhow::Error) -> String {
    tracing::warn!(%error, "init could not inspect the session store");
    "invalid; run `rustain doctor` for details".into()
}

/// The `active_profile` stored in `config.toml`, if any (`activeProfile` is
/// its accepted alias). Unreadable or unparsable files store nothing.
fn read_stored_active_profile(path: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let table: toml::Table = toml::from_str(&text).ok()?;
    table
        .get("active_profile")
        .or_else(|| table.get("activeProfile"))?
        .as_str()
        .map(str::to_owned)
}

/// Check which API key environment variable is set (if any).
/// Returns the variable name if found, None otherwise.
/// Checks ANTHROPIC_AUTH_TOKEN first (CC precedence), then ANTHROPIC_API_KEY.
/// Filters out empty and whitespace-only values. NEVER returns the key value (NFR11).
pub fn find_api_key_var() -> Option<&'static str> {
    use crate::infrastructure::utils::env_var_is_set;

    if env_var_is_set("ANTHROPIC_AUTH_TOKEN") {
        return Some("ANTHROPIC_AUTH_TOKEN");
    }
    if env_var_is_set("ANTHROPIC_API_KEY") {
        return Some("ANTHROPIC_API_KEY");
    }
    None
}

// AC4 guard: the wizard (`run_init_with_io`) does no network I/O (detect_api_key
// reads env only). The opt-in sign-in step after it is `rustain auth login`,
// whose offline result is that command's: `⚠  Could not confirm key — …
// stored unvalidated.` Any other live key-validation step MUST skip on
// transport error with:
// "⚠ Skipped API key validation (offline). Verify later with 'rustain doctor'."
/// Detect API key presence from environment variables.
/// Returns true if a key was found and user confirmed, false otherwise.
/// NEVER displays the key value (NFR11).
fn detect_api_key<R: BufRead, W: Write>(
    api_key_var: Option<&str>,
    input: &mut R,
    output: &mut W,
) -> Result<bool> {
    if let Some(var_name) = api_key_var
        && prompt_yes_no(&format!("Found {var_name}. Use this?"), input, output)?
    {
        return Ok(true);
    }

    writeln!(output)?;
    writeln!(output, "Set ANTHROPIC_API_KEY in your shell profile:")?;
    writeln!(output)?;
    writeln!(output, "  export ANTHROPIC_API_KEY=sk-ant-...")?;
    writeln!(output)?;
    writeln!(
        output,
        "Get your API key at: https://console.anthropic.com/"
    )?;
    writeln!(output)?;
    Ok(false)
}

/// Create required directories.
pub fn create_directories(config_dir: &std::path::Path, workspace: &std::path::Path) -> Result<()> {
    // config_dir is already created by paths::config_dir() or the override path
    std::fs::create_dir_all(config_dir).with_context(|| {
        format!(
            "Failed to create config directory: {}",
            config_dir.display()
        )
    })?;

    let claude_dir = workspace.join(".claude");
    std::fs::create_dir_all(&claude_dir).with_context(|| {
        format!(
            "Failed to create workspace config dir: {}",
            claude_dir.display()
        )
    })?;

    Ok(())
}

/// Write default config.toml from AppConfig::default().
pub fn write_config_toml(path: &std::path::Path) -> Result<()> {
    write_config_toml_keeping_profile(path, None)
}

/// [`write_config_toml`], carrying a previously stored `active_profile`
/// through the reset (Story C-12 AC2): the global overwrite resets settings,
/// never the operator's stored profile selection.
fn write_config_toml_keeping_profile(
    path: &std::path::Path,
    active_profile: Option<&str>,
) -> Result<()> {
    let mut config = AppConfig::default();
    if let Some(name) = active_profile {
        config.active_profile = name.to_owned();
    }
    let toml_content =
        toml::to_string_pretty(&config).context("Failed to serialize default config to TOML")?;

    let content = format!(
        "# Rustain Configuration\n\
         # Generated by rustain init\n\
         \n\
         {}\n\
         # profile = \"coding\"  # Available in a future release\n",
        toml_content
    );

    std::fs::write(path, content)
        .with_context(|| format!("Failed to write config file: {}", path.display()))?;

    Ok(())
}

/// Write default settings.json (CC-compatible format).
pub fn write_settings_json(path: &std::path::Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!("Failed to create settings directory: {}", parent.display())
        })?;
    }

    let settings = serde_json::json!({
        "permissions": {
            "allow": []
        }
    });

    let content =
        serde_json::to_string_pretty(&settings).context("Failed to serialize settings to JSON")?;

    std::fs::write(path, content)
        .with_context(|| format!("Failed to write settings file: {}", path.display()))?;

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileWriteStatus {
    Created,
    Replaced,
    Preserved,
}

impl FileWriteStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Replaced => "replaced",
            Self::Preserved => "preserved",
        }
    }
}

fn write_interaction_policy(
    path: &std::path::Path,
    response_mode: crate::domain::models::ResponseMode,
    notification: crate::domain::models::NotificationUrgency,
) -> Result<()> {
    let policy = crate::domain::models::IndividualPolicy {
        defaults: crate::domain::models::IndividualDefaults {
            response_mode: Some(response_mode),
            notification: Some(notification),
            ..Default::default()
        },
        ..Default::default()
    };
    let content = crate::adapters::policy::config::render_individual_policy(&policy)
        .map_err(anyhow::Error::new)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create policy dir: {}", parent.display()))?;
    }
    std::fs::write(path, content)
        .with_context(|| format!("Failed to write interaction policy: {}", path.display()))
}

fn prompt_response_mode<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
) -> Result<crate::domain::models::ResponseMode> {
    writeln!(output)?;
    writeln!(
        output,
        "── Team interaction (A2A) ─────────────────────────────"
    )?;
    writeln!(output, "When another team member's agent messages yours:")?;
    writeln!(output)?;
    writeln!(
        output,
        "  1. notify-and-wait   — show you the message and wait for your response   (recommended)"
    )?;
    writeln!(
        output,
        "  2. notify-and-draft  — draft a reply for your approval"
    )?;
    writeln!(
        output,
        "  3. notify-and-auto   — send the reply automatically and show you what was sent"
    )?;
    Ok(match prompt_choice(input, output)? {
        2 => crate::domain::models::ResponseMode::NotifyAndDraft,
        3 => crate::domain::models::ResponseMode::NotifyAndAuto,
        _ => crate::domain::models::ResponseMode::NotifyAndWait,
    })
}

fn prompt_notification_urgency<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
) -> Result<crate::domain::models::NotificationUrgency> {
    writeln!(output)?;
    writeln!(output, "Interruption level for incoming A2A messages:")?;
    writeln!(
        output,
        "  1. queue     — surface at the next idle moment          (recommended)"
    )?;
    writeln!(output, "  2. immediate — interrupt current work")?;
    writeln!(
        output,
        "  3. digest    — batch into a summary every 15 minutes"
    )?;
    writeln!(output)?;
    writeln!(
        output,
        "There is no silent mode. Your log sees everything immediately;"
    )?;
    writeln!(output, "this dial only sets how loudly you're interrupted.")?;
    writeln!(output, "Change anytime: .rustain/a2a-interaction.toml")?;
    Ok(match prompt_choice(input, output)? {
        2 => crate::domain::models::NotificationUrgency::Immediate,
        3 => crate::domain::models::NotificationUrgency::Digest,
        _ => crate::domain::models::NotificationUrgency::Queue,
    })
}

fn prompt_choice<R: BufRead, W: Write>(input: &mut R, output: &mut W) -> Result<u8> {
    loop {
        write!(output, "Selection [1]: ")?;
        output.flush()?;
        let mut line = String::new();
        input.read_line(&mut line)?;
        match line.trim() {
            "" | "1" => return Ok(1),
            "2" => return Ok(2),
            "3" => return Ok(3),
            _ => writeln!(output, "Choose 1, 2, or 3.")?,
        }
    }
}

/// Display completion summary with absolute paths.
#[allow(clippy::too_many_arguments)]
fn display_summary<W: Write>(
    config_path: &std::path::Path,
    settings_path: &std::path::Path,
    interaction_policy_path: &std::path::Path,
    interaction_policy_status: FileWriteStatus,
    sessions: &str,
    api_key_found: bool,
    channel: &ChannelOutcome,
    output: &mut W,
) -> Result<()> {
    let api_status = if api_key_found {
        "\u{2713} Found"
    } else {
        "\u{2717} Not set"
    };

    writeln!(output)?;
    writeln!(output, "rustain init completed!")?;
    writeln!(output)?;
    writeln!(output, "Configuration:")?;
    writeln!(output, "  Global config:    {}", config_path.display())?;
    writeln!(output, "  Workspace config: {}", settings_path.display())?;
    writeln!(
        output,
        "  a2a-interaction.toml: {} ({})",
        interaction_policy_status.as_str(),
        interaction_policy_path.display()
    )?;
    writeln!(output, "  Sessions store:   {sessions}")?;
    writeln!(output)?;
    writeln!(output, "Settings:")?;
    writeln!(output, "  API key:       {api_status}")?;
    writeln!(output, "  Default model: {}", AppConfig::default().model)?;
    writeln!(output)?;
    writeln!(output, "Messaging channel:")?;
    for line in channel.summary_lines() {
        writeln!(output, "{line}")?;
    }
    writeln!(output)?;
    writeln!(output, "Next steps:")?;
    writeln!(output, "  Run `rustain` to start the TUI application")?;
    writeln!(
        output,
        "  Run `rustain doctor` to verify setup health (coming soon)"
    )?;
    Ok(())
}

/// Prompt the user with a yes/no question.
/// Returns true for 'y'/'Y'/any string starting with y, false otherwise.
fn prompt_yes_no<R: BufRead, W: Write>(
    question: &str,
    input: &mut R,
    output: &mut W,
) -> std::io::Result<bool> {
    write!(output, "{question} [y/n] ")?;
    output.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(line.trim().starts_with(['y', 'Y']))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    /// The pre-C-12 wizard cases: the channel step is skipped without a read.
    const NO_CHANNEL: ChannelSetup<'static> = ChannelSetup {
        requested: "coding",
        features: ChannelFeatures {
            telegram: false,
            slack: false,
        },
        prompts: false,
    };

    #[test]
    fn story21_14_the_response_mode_menu_describes_each_choice_in_plain_words() {
        let mut input = std::io::Cursor::new(b"\n".to_vec());
        let mut output = Vec::new();
        prompt_response_mode(&mut input, &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for expected in [
            "  1. notify-and-wait   — show you the message and wait for your response   (recommended)",
            "  2. notify-and-draft  — draft a reply for your approval",
            "  3. notify-and-auto   — send the reply automatically and show you what was sent",
        ] {
            assert!(
                lines.contains(&expected),
                "{expected:?} missing from {lines:?}"
            );
        }
    }

    #[test]
    fn test_write_config_toml_creates_valid_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_path = tmp.path().join("config.toml");

        write_config_toml(&config_path).unwrap();

        let content = std::fs::read_to_string(&config_path).unwrap();
        assert!(content.contains("# Rustain Configuration"));
        assert!(content.contains("# Generated by rustain init"));
        assert!(content.contains("claude-sonnet-4-6"));
        assert!(content.contains("log_level"));
        assert!(content.contains("log_max_size_mb"));
        assert!(content.contains("log_retain_count"));
        assert!(content.contains("# profile = \"coding\""));

        // Round-trip: parse back to AppConfig
        // Strip comment lines for TOML parsing
        let toml_lines: String = content
            .lines()
            .filter(|l| !l.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed: AppConfig = toml::from_str(&toml_lines).unwrap();
        let default = AppConfig::default();
        assert_eq!(parsed.model, default.model);
        assert_eq!(parsed.log_level, default.log_level);
        assert_eq!(parsed.log_max_size_mb, default.log_max_size_mb);
        assert_eq!(parsed.log_retain_count, default.log_retain_count);
    }

    #[test]
    fn test_write_settings_json_creates_valid_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let settings_path = tmp.path().join(".claude").join("settings.json");

        write_settings_json(&settings_path).unwrap();

        let content = std::fs::read_to_string(&settings_path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(parsed["permissions"]["allow"], serde_json::json!([]));
    }

    #[test]
    fn test_create_directories() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_dir = tmp.path().join("config").join("rustain");
        let workspace = tmp.path().join("workspace");

        create_directories(&config_dir, &workspace).unwrap();

        assert!(config_dir.exists());
        assert!(workspace.join(".claude").exists());
        assert!(!workspace.join(".claude").join("sessions").exists());
    }

    #[test]
    #[serial]
    fn test_find_api_key_var_prefers_auth_token() {
        // Save originals
        let orig_token = std::env::var("ANTHROPIC_AUTH_TOKEN").ok(); // CONFORMANCE_EXCEPTION: test backup/restore
        let orig_key = std::env::var("ANTHROPIC_API_KEY").ok(); // CONFORMANCE_EXCEPTION: test backup/restore

        // SAFETY: Test-only env manipulation. Tests using env vars must run
        // with --test-threads=1 or accept potential flakiness.
        unsafe {
            // Both set — AUTH_TOKEN takes precedence
            std::env::set_var("ANTHROPIC_AUTH_TOKEN", "tok");
            std::env::set_var("ANTHROPIC_API_KEY", "key");
            assert_eq!(find_api_key_var(), Some("ANTHROPIC_AUTH_TOKEN"));

            // Only API_KEY set
            std::env::remove_var("ANTHROPIC_AUTH_TOKEN");
            assert_eq!(find_api_key_var(), Some("ANTHROPIC_API_KEY"));

            // Neither set
            std::env::remove_var("ANTHROPIC_API_KEY");
            assert_eq!(find_api_key_var(), None);

            // Whitespace-only should be treated as absent
            std::env::set_var("ANTHROPIC_API_KEY", "   ");
            assert_eq!(find_api_key_var(), None);

            // Empty string should be treated as absent
            std::env::set_var("ANTHROPIC_API_KEY", "");
            assert_eq!(find_api_key_var(), None);

            // Restore originals
            match orig_token {
                Some(v) => std::env::set_var("ANTHROPIC_AUTH_TOKEN", v),
                None => std::env::remove_var("ANTHROPIC_AUTH_TOKEN"),
            }
            match orig_key {
                Some(v) => std::env::set_var("ANTHROPIC_API_KEY", v),
                None => std::env::remove_var("ANTHROPIC_API_KEY"),
            }
        }
    }

    #[test]
    fn test_config_toml_roundtrip() {
        let default = AppConfig::default();
        let toml_str = toml::to_string_pretty(&default).unwrap();
        let parsed: AppConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.model, default.model);
        assert_eq!(parsed.log_level, default.log_level);
        assert_eq!(parsed.log_max_size_mb, default.log_max_size_mb);
        assert_eq!(parsed.log_retain_count, default.log_retain_count);
    }

    /// AC4 guard: `find_api_key_var` reads only environment variables — no network I/O.
    /// `detect_api_key` delegates to `find_api_key_var` + `prompt_yes_no` (stdin only).
    /// `run_init_with_io` calls `detect_api_key`, `create_directories`, `write_config_toml`,
    /// `write_settings_json`, and `display_summary` — all pure file/env/stdio operations.
    /// Therefore the wizard completes with no network by construction; only the
    /// opt-in sign-in step (`rustain auth login`) may reach a provider.
    /// This test exercises `find_api_key_var` with no API keys set, confirming it returns
    /// `None` without any network call, satisfying AC4's offline guard.
    #[test]
    // Shares the `ANTHROPIC_*` process-global env with
    // `test_find_api_key_var_prefers_auth_token`, which was already
    // `#[serial]`. Without the pair being serialized, whichever ran first
    // cleared the other's fixture — a pre-existing race the test itself
    // documented as "accept potential flakiness". `#[serial]` removes it
    // instead of accepting it.
    #[serial]
    fn test_init_completes_offline_guard() {
        // Save originals
        let orig_token = std::env::var("ANTHROPIC_AUTH_TOKEN").ok(); // CONFORMANCE_EXCEPTION: test backup/restore
        let orig_key = std::env::var("ANTHROPIC_API_KEY").ok(); // CONFORMANCE_EXCEPTION: test backup/restore

        // SAFETY: Test-only env manipulation, serialized against its twin above.
        unsafe {
            std::env::remove_var("ANTHROPIC_AUTH_TOKEN");
            std::env::remove_var("ANTHROPIC_API_KEY");
        }

        // find_api_key_var is the network-relevant function in the init path.
        // It only reads env vars — no reqwest, no HTTP, no DNS.
        assert_eq!(
            find_api_key_var(),
            None,
            "AC4: find_api_key_var must not require network"
        );

        // Also verify the pure file-writing helpers complete offline.
        let tmp = tempfile::TempDir::new().unwrap();
        let config_dir = tmp.path().join("config");
        let workspace = tmp.path().join("workspace");
        create_directories(&config_dir, &workspace).unwrap();
        write_config_toml(&config_dir.join("config.toml")).unwrap();
        write_settings_json(&workspace.join(".claude").join("settings.json")).unwrap();

        // Restore originals
        unsafe {
            match orig_token {
                Some(v) => std::env::set_var("ANTHROPIC_AUTH_TOKEN", v),
                None => std::env::remove_var("ANTHROPIC_AUTH_TOKEN"),
            }
            match orig_key {
                Some(v) => std::env::set_var("ANTHROPIC_API_KEY", v),
                None => std::env::remove_var("ANTHROPIC_API_KEY"),
            }
        }
    }
    #[test]
    fn interaction_policy_defaults_round_trip_and_existing_file_is_preserved() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_dir = tmp.path().join("config");
        let workspace = tmp.path().join("workspace");
        let mut input = std::io::Cursor::new(b"\n\n".to_vec());
        let mut output = Vec::new();

        run_init_with_io(
            Some(config_dir.clone()),
            Some(workspace.clone()),
            true,
            None,
            &NO_CHANNEL,
            &mut input,
            &mut output,
        )
        .unwrap();

        let policy_path = workspace.join(".rustain").join("a2a-interaction.toml");
        let original = std::fs::read(&policy_path).unwrap();
        let loaded = crate::adapters::policy::load_workspace_policies(&workspace).unwrap();
        assert_eq!(
            loaded.individual.defaults.response_mode,
            Some(crate::domain::models::ResponseMode::NotifyAndWait)
        );
        assert_eq!(
            loaded.individual.defaults.notification,
            Some(crate::domain::models::NotificationUrgency::Queue)
        );
        let first_output = String::from_utf8(output).unwrap();
        assert!(first_output.contains("There is no silent mode."));
        assert!(first_output.contains("a2a-interaction.toml: created"));

        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let mut output = Vec::new();
        run_init_with_io(
            Some(config_dir),
            Some(workspace),
            true,
            None,
            &NO_CHANNEL,
            &mut input,
            &mut output,
        )
        .unwrap();

        assert_eq!(std::fs::read(policy_path).unwrap(), original);
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("a2a-interaction.toml: preserved")
        );
    }

    #[test]
    fn policy_only_existing_file_is_preserved_without_overwrite() {
        // B7: the overwrite guard must protect an existing
        // a2a-interaction.toml even when config.toml and settings.json do not
        // yet exist. A mutant that drops `policy_existed` from the guard
        // would compute overwrite=true here (no config/settings exist) and
        // silently overwrite operator policy — this test goes RED for it.
        let tmp = tempfile::TempDir::new().unwrap();
        let config_dir = tmp.path().join("config");
        let workspace = tmp.path().join("workspace");
        let policy_dir = workspace.join(".rustain");
        std::fs::create_dir_all(&policy_dir).unwrap();
        let policy_path = policy_dir.join("a2a-interaction.toml");
        // Distinct from the safe-pole defaults so an overwrite is detectable.
        let original = b"# operator-authored\n[interaction.defaults]\nresponse_mode = \"notify-and-auto\"\nnotification = \"immediate\"\n";
        std::fs::write(&policy_path, original).unwrap();

        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let mut output = Vec::new();
        run_init_with_io(
            Some(config_dir),
            Some(workspace.clone()),
            true,
            None,
            &NO_CHANNEL,
            &mut input,
            &mut output,
        )
        .unwrap();

        assert_eq!(
            std::fs::read(&policy_path).unwrap(),
            original,
            "policy-only existing file must be preserved byte-for-byte without confirmation"
        );
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("a2a-interaction.toml: preserved"),
            "summary must report the policy-only file as preserved"
        );
    }

    #[test]
    fn confirmed_policy_overwrite_replaces_with_selected_values() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_dir = tmp.path().join("config");
        let workspace = tmp.path().join("workspace");
        let mut input = std::io::Cursor::new(b"\n\n".to_vec());
        let mut output = Vec::new();
        run_init_with_io(
            Some(config_dir.clone()),
            Some(workspace.clone()),
            true,
            None,
            &NO_CHANNEL,
            &mut input,
            &mut output,
        )
        .unwrap();

        let mut input = std::io::Cursor::new(b"y\n3\n2\n".to_vec());
        let mut output = Vec::new();
        run_init_with_io(
            Some(config_dir),
            Some(workspace.clone()),
            true,
            None,
            &NO_CHANNEL,
            &mut input,
            &mut output,
        )
        .unwrap();

        let loaded = crate::adapters::policy::load_workspace_policies(&workspace).unwrap();
        assert_eq!(
            loaded.individual.defaults.response_mode,
            Some(crate::domain::models::ResponseMode::NotifyAndAuto)
        );
        assert_eq!(
            loaded.individual.defaults.notification,
            Some(crate::domain::models::NotificationUrgency::Immediate)
        );
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("a2a-interaction.toml: replaced")
        );
    }

    #[test]
    fn non_tty_init_still_writes_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_dir = tmp.path().join("config");
        let workspace = tmp.path().join("workspace");
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::new();

        let error = run_init_with_io(
            Some(config_dir.clone()),
            Some(workspace.clone()),
            false,
            None,
            &NO_CHANNEL,
            &mut input,
            &mut output,
        )
        .unwrap_err();

        assert!(error.to_string().contains("interactive terminal"));
        assert!(!config_dir.exists());
        assert!(!workspace.exists());
        assert!(output.is_empty());
    }

    /// Scripted answers; counts every read.
    struct Answers {
        lines: std::collections::VecDeque<Option<String>>,
        reads: usize,
    }
    impl Answers {
        fn new(lines: &[Option<&str>]) -> Self {
            Self {
                lines: lines.iter().map(|l| l.map(str::to_owned)).collect(),
                reads: 0,
            }
        }
    }
    impl LineSource for Answers {
        fn next_line(&mut self) -> BoxFuture<'_, Option<String>> {
            self.reads += 1;
            let line = self.lines.pop_front().flatten();
            Box::pin(async move { line })
        }
    }

    /// Records each sign-in (provider and the configuration it was given).
    struct Recorder {
        calls: std::sync::mpsc::Sender<(String, String)>,
        fail: bool,
        provider_settings: serde_json::Value,
    }
    impl InitSignIn for Recorder {
        fn login<'a>(&'a self, provider: &'a str, app: &'a AppConfig) -> BoxFuture<'a, Result<()>> {
            assert_eq!(
                serde_json::to_value(&app.provider).unwrap(),
                self.provider_settings
            );
            let _ = self.calls.send((provider.to_owned(), app.model.clone()));
            let fail = self.fail;
            Box::pin(async move {
                if fail {
                    anyhow::bail!("scripted failure")
                }
                Ok(())
            })
        }
    }

    struct Step {
        output: String,
        calls: Vec<(String, String)>,
        reads: usize,
    }

    async fn step(tty: TtyFlags, answers: &[Option<&str>], fail: bool) -> Step {
        step_with_config(
            tty,
            answers,
            fail,
            AppConfig {
                model: "reload-marker".into(),
                ..AppConfig::default()
            },
        )
        .await
    }

    async fn step_with_config(
        tty: TtyFlags,
        answers: &[Option<&str>],
        fail: bool,
        app: AppConfig,
    ) -> Step {
        let tmp = tempfile::TempDir::new().unwrap();
        let store: Arc<dyn AuthStorePort> = Arc::new(
            crate::adapters::auth_store::FileAuthStore::at(tmp.path().join("auth.json")),
        );
        let reload = || Ok(app.clone());
        let (calls, recorded) = std::sync::mpsc::channel();
        let mut lines = Answers::new(answers);
        let mut output = Vec::new();
        run_sign_in_step(
            tty,
            &reload,
            &store,
            &mut lines,
            &mut output,
            &Recorder {
                calls,
                fail,
                provider_settings: serde_json::to_value(&app.provider).unwrap(),
            },
        )
        .await
        .unwrap();
        Step {
            output: String::from_utf8(output).unwrap(),
            calls: recorded.try_iter().collect(),
            reads: lines.reads,
        }
    }

    const TTY: TtyFlags = TtyFlags {
        stdin: true,
        stdout: true,
        stderr: true,
    };

    /// K7: yes → the startup loader's list → the chosen target signs in with
    /// that pass's configuration → the list again → end of input finishes.
    #[tokio::test]
    async fn sign_in_step_lists_logs_in_and_lists_again() {
        let targets = crate::adapters::auth::host::login_targets(&AppConfig::default());
        let second = format!("  2. {} — ", targets[1].display);
        let run = step(TTY, &[Some("y\n"), Some("2\n"), None], false).await;
        assert_eq!(
            run.calls,
            [(targets[1].id.clone(), "reload-marker".to_owned())]
        );
        assert_eq!(run.output.matches(&second).count(), 2, "{}", run.output);
        assert!(
            run.output
                .contains("Sign in to a model provider now? [y/n] ")
        );
        assert!(run.output.contains(&format!(
            "Provider [1-{}, Enter to finish]: ",
            targets.len()
        )));
        assert!(!run.output.contains("Choose another provider"));

        // A failed login: only the continue line separates the lists; an
        // invalid choice asks again; Enter finishes.
        let failed = step(
            TTY,
            &[Some("Y\n"), Some("x\n"), Some("1\n"), Some("\n")],
            true,
        )
        .await;
        assert_eq!(failed.calls.len(), 1);
        let after_prompt = failed
            .output
            .split(&format!(
                "Provider [1-{}, Enter to finish]: ",
                targets.len()
            ))
            .collect::<Vec<_>>();
        assert_eq!(
            after_prompt[1],
            format!("Choose 1-{}, or press Enter to finish.\n", targets.len())
        );
        assert!(
            after_prompt[2]
                .starts_with("Choose another provider or press Enter to finish.\n\n  1. "),
            "{:?}",
            after_prompt[2]
        );

        // Anything but yes skips the step.
        let no = step(TTY, &[Some("n\n")], false).await;
        assert!(no.calls.is_empty());
        assert!(!no.output.contains("  1. "));
        assert_eq!(no.reads, 1);
    }

    /// K-H6: inspect actual numbered output, not the target helper alone.
    #[tokio::test]
    async fn sign_in_step_omits_unread_provider_rows() {
        for case in ["disabled", "alias", "enabled"] {
            let mut app = AppConfig {
                model: format!("reload-{case}"),
                ..AppConfig::default()
            };
            let mut cfg = crate::adapters::auth::host::plan("openai", &app)
                .unwrap()
                .validation_config;
            cfg.enabled = case != "disabled";
            cfg.api_key_env = "RUSTAIN_INIT_EVIDENCE_UNUSED_KEY".into();
            app.provider.insert("openai".into(), cfg.clone());
            if case == "alias" {
                app.provider.remove("openai");
                cfg.provider_id = "work".into();
                cfg.kind = Some("openai".into());
                // The alias also displays as OpenAI; omit its own login target
                // so printed OpenAI rows unambiguously mean the built-in.
                cfg.api_key_env.clear();
                app.provider.insert("work".into(), cfg.clone());
            }
            cfg.provider_id = "readable".into();
            cfg.kind = Some("openai-compatible".into());
            cfg.api_key_env = "RUSTAIN_INIT_EVIDENCE_UNUSED_KEY".into();
            cfg.enabled = true;
            app.provider.insert("readable".into(), cfg);
            let targets = crate::adapters::auth::host::login_targets(&app);
            let selected = targets
                .iter()
                .position(|target| target.id == "readable")
                .unwrap()
                + 1;
            let choice = format!("{selected}\n");
            let run =
                step_with_config(TTY, &[Some("y\n"), Some(&choice), Some("\n")], false, app).await;
            let rows: Vec<_> = run
                .output
                .lines()
                .filter_map(|line| {
                    let (number, rest) = line.trim_start().split_once(". ")?;
                    number.parse::<usize>().ok().map(|n| (n, rest))
                })
                .collect();
            let openai_rows: Vec<_> = rows
                .iter()
                .filter(|(_, row)| row.starts_with("OpenAI — "))
                .collect();
            assert_eq!(
                openai_rows.len(),
                if case == "enabled" { 2 } else { 0 },
                "{case}: {}",
                run.output
            );
            if case == "enabled" {
                assert!(
                    openai_rows
                        .iter()
                        .all(|(_, row)| *row == "OpenAI — not signed in"),
                    "{}",
                    run.output
                );
            }
            assert!(
                rows.iter()
                    .any(|(n, row)| *n == selected && row.starts_with("readable — ")),
                "{}",
                run.output
            );
            assert!(
                run.output.contains(&format!(
                    "Provider [1-{}, Enter to finish]: ",
                    targets.len()
                )),
                "{}",
                run.output
            );
            assert_eq!(run.calls, [("readable".into(), format!("reload-{case}"))]);
            assert_eq!(run.reads, 3);
        }
    }

    /// K7 gate: stdout or stderr off a terminal skips the step without a read.
    #[tokio::test]
    async fn sign_in_step_needs_every_stream_on_a_terminal() {
        for tty in [
            TtyFlags {
                stdout: false,
                ..TTY
            },
            TtyFlags {
                stderr: false,
                ..TTY
            },
        ] {
            let run = step(tty, &[Some("y\n"), Some("1\n")], false).await;
            assert_eq!(run.output, format!("{SIGN_IN_SKIPPED}\n"), "{tty:?}");
            assert_eq!(
                SIGN_IN_SKIPPED,
                "Skipping provider sign-in (not an interactive terminal). Run `rustain auth login <provider>` to sign in later."
            );
            assert!(run.calls.is_empty(), "{tty:?}");
            assert_eq!(run.reads, 0, "{tty:?}");
        }
    }

    /// A world with a stored non-default selection (`travel`) and a separate
    /// user profile `work` that the channel step targets.
    struct C12World {
        _tmp: tempfile::TempDir,
        config_dir: PathBuf,
        workspace: PathBuf,
        work: PathBuf,
    }

    const C12_WORK: &str = "# Dana's work assistant\nname = \"work\"\nextends = \"base\"\n";

    fn c12_world() -> C12World {
        let tmp = tempfile::TempDir::new().unwrap();
        let config_dir = tmp.path().join("config");
        let profiles = config_dir.join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(
            config_dir.join("config.toml"),
            "active_profile = \"travel\"\nmodel = \"operator-model\"\n",
        )
        .unwrap();
        let work = profiles.join("work.toml");
        std::fs::write(&work, C12_WORK).unwrap();
        C12World {
            workspace: tmp.path().join("workspace"),
            config_dir,
            work,
            _tmp: tmp,
        }
    }

    fn c12_run(world: &C12World, prompts: bool, answers: &[u8]) -> (String, u64) {
        let channel = ChannelSetup {
            requested: "work",
            features: ChannelFeatures {
                telegram: true,
                slack: true,
            },
            prompts,
        };
        let mut input = std::io::Cursor::new(answers.to_vec());
        let mut output = Vec::new();
        run_init_with_io(
            Some(world.config_dir.clone()),
            Some(world.workspace.clone()),
            true,
            None,
            &channel,
            &mut input,
            &mut output,
        )
        .unwrap();
        (String::from_utf8(output).unwrap(), input.position())
    }

    /// C-12 AC2: an accepted global overwrite resets settings but carries the
    /// stored `active_profile` (here not the channel destination) through, and
    /// its "y" is not channel consent: Enter at the channel confirmation
    /// leaves the profile byte-identical. A confirmed save also keeps it.
    #[test]
    fn c12_overwrite_keeps_the_stored_selection_and_is_not_channel_consent() {
        let world = c12_world();
        let config_path = world.config_dir.join("config.toml");
        // Overwrite y, two policy defaults, Slack, one ID, Enter (No).
        let (text, _) = c12_run(&world, true, b"y\n\n\n2\nU012ABCDEF\n\n");
        let config = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            !config.contains("operator-model"),
            "the overwrite reset settings"
        );
        assert_eq!(
            read_stored_active_profile(&config_path).as_deref(),
            Some("travel")
        );
        assert_eq!(std::fs::read_to_string(&world.work).unwrap(), C12_WORK);
        assert!(text.contains("Save, replacing this profile's channel settings? [y/N] "));
        assert!(
            text.contains("Messaging channel:\n  Channel setup skipped.\n"),
            "{text}"
        );

        let (text, _) = c12_run(&world, true, b"y\n\n\n2\nU012ABCDEF\ny\n");
        assert_eq!(
            read_stored_active_profile(&config_path).as_deref(),
            Some("travel")
        );
        let saved = std::fs::read_to_string(&world.work).unwrap();
        assert!(saved.starts_with(C12_WORK), "{saved}");
        assert!(
            saved.contains("allowed_user_ids = [\"U012ABCDEF\"]"),
            "{saved}"
        );
        assert!(
            text.contains("  Slack settings saved (not connected).\n"),
            "{text}"
        );
        assert!(
            text.contains("    rustain --profile work daemon start\n"),
            "{text}"
        );
    }

    /// C-12 AC1: a redirected stdout skips only the channel step — the setup
    /// questions still read their answers, the channel step reads nothing.
    #[test]
    fn c12_redirected_stdout_skips_only_the_channel_step() {
        let world = c12_world();
        // Overwrite y, two policy answers; "2\n" stays unread.
        let answers = b"y\n3\n2\n2\n";
        let (text, read) = c12_run(&world, false, answers);
        assert_eq!(read, (answers.len() - 2) as u64, "{text}");
        assert!(text.contains("Messaging channel setup skipped (output is not a terminal).\n"));
        assert!(!text.contains("Selection [3]"), "{text}");
        assert!(text.contains("  Channel setup skipped.\n"), "{text}");
        assert_eq!(std::fs::read_to_string(&world.work).unwrap(), C12_WORK);
        let policy = crate::adapters::policy::load_workspace_policies(&world.workspace).unwrap();
        assert_eq!(
            policy.individual.defaults.response_mode,
            Some(crate::domain::models::ResponseMode::NotifyAndAuto)
        );
    }

    /// C-12 AC1: the refusal names no flag that does not exist.
    #[test]
    fn c12_no_terminal_error_offers_no_non_interactive_flag() {
        assert!(NOT_A_TERMINAL.starts_with("rustain init requires an interactive terminal."));
        assert!(!NOT_A_TERMINAL.contains("--non-interactive"));
        assert!(NOT_A_TERMINAL.contains("docs/profiles.md"));
    }
}
