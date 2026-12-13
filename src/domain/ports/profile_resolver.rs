//! Profile resolver port — implemented by adapters that load profile definitions
//! and produce ResolvedProfile values (adapter selection + AppConfig overrides).

use crate::domain::models::{ProfileDescriptor, ResolvedProfile};

pub trait ProfileResolver: Send + Sync {
    fn resolve_active(&self) -> Option<ResolvedProfile> {
        None
    }
    fn resolve_active_profile_defaults(&self) -> Option<figment::value::Value> {
        self.resolve_active().and_then(|r| r.overrides)
    }
    /// Files the active profile (and every profile it extends) was read from; empty
    /// for an embedded profile. A profile read from a location the agent can write
    /// authorizes no provider binding.
    fn source_files(&self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }
    /// Whether `source_files` is complete and bound to the descriptors that were read.
    /// `false` (a platform without descriptor paths, or a failed lookup) makes the
    /// profile fail closed: it authorizes no provider binding.
    fn source_verified(&self) -> bool {
        true
    }
    fn list_profiles(&self) -> Vec<ProfileDescriptor> {
        Vec::new()
    }
}
