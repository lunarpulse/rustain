//! Active-profile resolution helper — single-writer rule for deriving the
//! effective profile name from CLI flags, environment variables, and config.
//!
//! Extracted from `startup.rs:99-104` per Decision Gate 1.4 (Story 8.6a).
//!
//! Resolution order: `--profile` CLI flag → `RUSTAIN_PROFILE` env var →
//! `AppConfig.active_profile` field.

use crate::adapters::cli::commands::Cli;
use crate::domain::models::AppConfig;
use crate::infrastructure::utils::env_var_trimmed;

/// Derive the effective profile name from CLI flags, env vars, and config.
///
/// Resolution precedence:
/// 1. `cli.profile` (if non-empty)
/// 2. `RUSTAIN_PROFILE` environment variable
/// 3. `bootstrap_config.active_profile` (defaults to "coding")
pub fn effective_profile_name(cli: &Cli, bootstrap_config: &AppConfig) -> String {
    cli.profile
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| env_var_trimmed("RUSTAIN_PROFILE"))
        .unwrap_or_else(|| bootstrap_config.active_profile.clone())
}

/// The profile name an OPERATOR selected: `--profile`, then `RUSTAIN_PROFILE`,
/// then `active_profile` as read from operator-owned layers only
/// (`trusted_active`, `None` when no such layer sets it). Unlike
/// [`effective_profile_name`], a workspace file's `active_profile` never counts,
/// so a workspace cannot choose which installed profile authorizes failover.
pub fn operator_selected_profile(cli: &Cli, trusted_active: Option<String>) -> String {
    cli.profile
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| env_var_trimmed("RUSTAIN_PROFILE"))
        .or(trusted_active)
        .unwrap_or_else(|| AppConfig::default().active_profile)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes the env-manipulating tests — `RUSTAIN_PROFILE` is process-
    /// global, so concurrent set/remove across parallel test threads raced
    /// (pre-existing flake: `test_env_var_used_when_cli_absent` intermittently
    /// read "coding" instead of "env-profile"). Test-only; never held across
    /// `.await` (these are sync `#[test]`s).
    static PROFILE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(()); // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: test-only env-var serialization (profile_resolution tests), never across .await

    fn make_cli(profile: Option<&str>) -> Cli {
        Cli {
            log_level: None,
            command: None,
            new: false,
            session: None,
            snapshot_retention: None,
            config_file: None,
            model: None,
            config_override: Vec::new(),
            profile: profile.map(|s| s.to_string()),
            persona: None,
            memory: None,
            session_adapter: None,
            tools: None,
            channels: None,
            scheduler: None,
            context: None,
            tool_exposure: None,
            skill_exposure: None,
            sandbox_adapter: None,
            serve_a2a: None,
        }
    }

    fn make_config(active_profile: &str) -> AppConfig {
        let mut config = AppConfig::default();
        config.active_profile = active_profile.to_string();
        config
    }

    #[test]
    fn test_cli_profile_flag_wins() {
        let cli = make_cli(Some("custom-profile"));
        let config = make_config("coding");
        assert_eq!(effective_profile_name(&cli, &config), "custom-profile");
    }

    #[test]
    fn test_env_var_used_when_cli_absent() {
        let cli = make_cli(None);
        let config = make_config("coding");
        let _guard = PROFILE_ENV_LOCK.lock().unwrap();
        // Save original
        let orig = std::env::var("RUSTAIN_PROFILE").ok();
        // CONFORMANCE_EXCEPTION: test env manipulation
        unsafe {
            std::env::set_var("RUSTAIN_PROFILE", "env-profile");
        }
        let result = effective_profile_name(&cli, &config);
        match orig {
            Some(v) => unsafe { std::env::set_var("RUSTAIN_PROFILE", v) },
            None => unsafe { std::env::remove_var("RUSTAIN_PROFILE") },
        }
        assert_eq!(result, "env-profile");
    }

    #[test]
    fn test_config_active_profile_used_when_cli_and_env_absent() {
        let cli = make_cli(None);
        let config = make_config("coding");
        let _guard = PROFILE_ENV_LOCK.lock().unwrap();
        // Remove env var if set
        let orig = std::env::var("RUSTAIN_PROFILE").ok(); // CONFORMANCE_EXCEPTION: test env save/restore
        unsafe { std::env::remove_var("RUSTAIN_PROFILE") };
        let result = effective_profile_name(&cli, &config);
        if let Some(v) = orig {
            unsafe { std::env::set_var("RUSTAIN_PROFILE", v) }
        }
        assert_eq!(result, "coding");
    }

    #[test]
    fn test_empty_cli_string_falls_through_to_env() {
        let cli = make_cli(Some(""));
        let config = make_config("coding");
        let _guard = PROFILE_ENV_LOCK.lock().unwrap();
        // Remove env var if set
        let orig = std::env::var("RUSTAIN_PROFILE").ok(); // CONFORMANCE_EXCEPTION: test env save/restore
        unsafe { std::env::remove_var("RUSTAIN_PROFILE") };
        let result = effective_profile_name(&cli, &config);
        if let Some(v) = orig {
            unsafe { std::env::set_var("RUSTAIN_PROFILE", v) }
        }
        // Empty CLI string → falls through → config
        assert_eq!(result, "coding");
    }
}
