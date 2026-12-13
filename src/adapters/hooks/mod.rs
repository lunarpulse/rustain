//! Operator-registered hooks: the confined hook runner (Story 23.2a, FR183, D-47, D-48,
//! D-106; ADR-23-2-01).
//!
//! Hooks are default-off. No hook runs unless the operator registers one in the platform
//! per-user `hooks.toml` ([`source`]); no workspace, project layer, environment override,
//! profile, model or peer can register or alter one, and nothing bundled ever runs. A
//! registered check runs only under an enforcing isolation backend ([`runner`]); one that
//! cannot be confined does not run and the refusal is surfaced.

pub mod driver;
pub mod registry;
pub mod runner;
pub mod source;

#[cfg(test)]
mod tests;

pub use registry::{HookRegistry, ResultProtocol, TrustGuard};
pub use runner::ConfinedHookRunner;
pub use source::{HOOKS_FILE, SourceError, SourceProblem, platform_hooks_path, read_source};

/// Why the operator's registration could not be loaded into a runner. Never "no hooks".
#[derive(Debug)]
pub enum HooksError {
    Source(SourceError),
    Registry(registry::RegistryError),
    /// The platform per-user source exists but this host cannot enforce the confinement.
    Setup(String),
}

impl std::fmt::Display for HooksError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Source(error) => error.fmt(f),
            Self::Registry(error) => error.fmt(f),
            Self::Setup(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for HooksError {}

impl From<SourceError> for HooksError {
    fn from(error: SourceError) -> Self {
        Self::Source(error)
    }
}

impl From<registry::RegistryError> for HooksError {
    fn from(error: registry::RegistryError) -> Self {
        Self::Registry(error)
    }
}

/// Load the operator's registration from `path` (the platform location in production).
/// `Ok(None)` only for a genuinely missing registration.
pub fn load_registry(
    path: &std::path::Path,
    guard: &TrustGuard,
) -> Result<Option<HookRegistry>, HooksError> {
    let Some(text) = read_source(path)? else {
        return Ok(None);
    };
    let registry = HookRegistry::parse(&text, guard)?;
    // A file that registers nothing arms nothing.
    Ok((!registry.is_empty()).then_some(registry))
}
