//! macOS sandbox, the part a Linux host can prove (Story 23.16).
//!
//! - [`translate`]: a validated policy and the complete deny set to Seatbelt
//!   profile text.
//! - [`MacosSandbox`]: a manager that translates per `apply` and hands the
//!   text to a [`MacosApplier`], the seam Story 23.5 fills with the native
//!   mechanism. This slice ships no applier: only test appliers exist, and the
//!   resolver reaches this manager only through an injected probe.
//! - [`MacosRefusal`]: the manager of a macOS host that cannot enforce. Every
//!   `apply` fails, so no tool command and no MCP server starts unconfined.
//!
//! `for_child`, `apply_document_only` and `apply_hook_profile` keep the trait's
//! `Unsupported` default on both managers.

mod profile;

pub use profile::translate;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::process::Command;

use crate::domain::models::sandbox::SandboxPolicy;
use crate::domain::models::sandbox::{SandboxAdapterKind, SandboxError};
use crate::domain::ports::SandboxManager;

/// The applier seam: profile text in, "applied before exec" or an error out.
///
/// An implementation must arrange that `cmd` starts under `profile`, or fail:
/// it must never let `cmd` run unconfined and report success.
pub trait MacosApplier: Send + Sync + std::fmt::Debug {
    fn apply_profile(&self, cmd: &mut Command, profile: &str) -> Result<(), SandboxError>;
}

impl<T: MacosApplier + ?Sized> MacosApplier for Arc<T> {
    fn apply_profile(&self, cmd: &mut Command, profile: &str) -> Result<(), SandboxError> {
        (**self).apply_profile(cmd, profile)
    }
}

/// The macOS manager over an applier. `deny` is the complete deny set,
/// canonical, not filtered by the writable roots (a profile can subtract).
#[derive(Debug)]
pub struct MacosSandbox<A: MacosApplier> {
    applier: A,
    deny: Vec<PathBuf>,
}

impl<A: MacosApplier> MacosSandbox<A> {
    pub fn new(applier: A, deny: Vec<PathBuf>) -> Self {
        Self { applier, deny }
    }
}

#[async_trait]
impl<A: MacosApplier + 'static> SandboxManager for MacosSandbox<A> {
    fn kind(&self) -> SandboxAdapterKind {
        SandboxAdapterKind::MacosSeatbelt
    }

    async fn apply(&self, cmd: &mut Command, policy: &SandboxPolicy) -> Result<(), SandboxError> {
        crate::infrastructure::sandbox::admit_launch(policy)?;
        let profile = translate(policy, &self.deny)?;
        self.applier.apply_profile(cmd, &profile)
    }
}

/// The manager of a macOS host that cannot apply the sandbox: rejects every
/// `apply`, in every permission mode and for every policy.
#[derive(Debug)]
pub struct MacosRefusal {
    reason: String,
}

impl MacosRefusal {
    pub fn new(reason: String) -> Self {
        Self { reason }
    }
}

#[async_trait]
impl SandboxManager for MacosRefusal {
    fn kind(&self) -> SandboxAdapterKind {
        SandboxAdapterKind::MacosRefusal
    }

    async fn apply(&self, _cmd: &mut Command, _policy: &SandboxPolicy) -> Result<(), SandboxError> {
        Err(SandboxError::Refused(self.reason.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex; // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: test recorder, short sync critical section, never across .await (Story 23.16)

    #[derive(Debug, Default)]
    struct Recording {
        profiles: Mutex<Vec<String>>,
    }

    impl MacosApplier for Recording {
        fn apply_profile(&self, _cmd: &mut Command, profile: &str) -> Result<(), SandboxError> {
            self.profiles.lock().unwrap().push(profile.to_string());
            Ok(())
        }
    }

    fn write_policy() -> SandboxPolicy {
        SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![PathBuf::from("/work/ws")],
            read_only_paths: vec![],
            network: false,
        }
    }

    #[tokio::test]
    async fn the_manager_hands_the_translated_profile_to_the_applier() {
        let recording = Arc::new(Recording::default());
        let manager = MacosSandbox::new(
            Arc::clone(&recording),
            vec![PathBuf::from("/work/data/auth.json")],
        );
        let mut cmd = Command::new("/bin/true");
        manager.apply(&mut cmd, &write_policy()).await.unwrap();
        let profiles = recording.profiles.lock().unwrap();
        assert_eq!(profiles.len(), 1);
        assert!(profiles[0].contains("(subpath \"/work/ws\")"));
        assert!(profiles[0].contains("(subpath \"/work/data/auth.json\")"));
    }

    #[tokio::test]
    async fn an_untranslatable_policy_never_reaches_the_applier() {
        let recording = Arc::new(Recording::default());
        let manager = MacosSandbox::new(Arc::clone(&recording), vec![]);
        let mut cmd = Command::new("/bin/true");
        let refused = manager.apply(&mut cmd, &SandboxPolicy::Permissive).await;
        assert!(matches!(refused, Err(SandboxError::Unsupported { .. })));
        assert!(recording.profiles.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_refusal_manager_rejects_every_policy() {
        let manager = MacosRefusal::new("no mechanism".into());
        for policy in [
            SandboxPolicy::Permissive,
            SandboxPolicy::ReadOnly { network: false },
            write_policy(),
        ] {
            let mut cmd = Command::new("/bin/true");
            assert!(
                matches!(
                    manager.apply(&mut cmd, &policy).await,
                    Err(SandboxError::Refused(_))
                ),
                "{policy:?}"
            );
        }
    }

    #[tokio::test]
    async fn child_document_and_hook_confinement_stay_unsupported() {
        let manager = MacosSandbox::new(Arc::new(Recording::default()), vec![]);
        assert!(matches!(
            manager.for_child(&[], None),
            Err(SandboxError::Unsupported { .. })
        ));
        let refusal = MacosRefusal::new("x".into());
        assert!(matches!(
            refusal.for_child(&[], None),
            Err(SandboxError::Unsupported { .. })
        ));
    }
}
