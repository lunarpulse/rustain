//! Sandbox adapter module (ADR-06-04, amended by ADR-23-1-01).
//!
//! `NoOpSandbox` (always composable; all platforms) and `LandlockSandbox`
//! (Linux only, `sandbox` cargo feature, part of `default`). The `macos` module
//! (Story 23.16) holds the Seatbelt profile translator, the manager over an
//! applier seam and the refusal manager; it compiles everywhere and ships no
//! native applier. The composition root picks one through
//! `infrastructure::sandbox::resolve_sandbox`.

pub mod macos;
pub mod net_deny;
pub mod noop;
pub use net_deny::{deny_network, deny_network_and_detach};
pub use noop::NoOpSandbox;

#[cfg(all(target_os = "linux", feature = "sandbox"))]
pub mod landlock;
#[cfg(all(target_os = "linux", feature = "sandbox"))]
pub use landlock::LandlockSandbox;
#[cfg(all(target_os = "linux", feature = "sandbox"))]
pub(crate) mod seccomp;
