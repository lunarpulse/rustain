//! Tool exposure strategies — adapter module per ADR-09-01 v2.2.
//!
//! Phase A ships `StaticFullExposure` (the passthrough default) and the
//! `CapabilityMatrix` stub (returns `Capability::Full` for every provider).
//! Phase B (Story 9.7) ships `MetaSearchExposure` + per-provider native
//! primitive wiring.

pub mod capability_matrix;
#[cfg(feature = "meta-search")]
pub mod meta_search;
pub mod static_full;

pub use capability_matrix::{Capability, CapabilityMatrix};
#[cfg(feature = "meta-search")]
pub use meta_search::MetaSearchExposure;
pub use static_full::StaticFullExposure;
