//! Skill exposure strategies — adapter module per ADR-09-02 v1.
//!
//! Phase A ships `L1MetadataExposure` (the spec-aligned default per ADR-09-02
//! §Decision, INVERTED from `ToolExposurePort`'s `StaticFullExposure` default
//! per evidence asymmetry — 7-signal ecosystem saturation + Anthropic Skills
//! spec mandate for Skills; partial ecosystem with Arcade single-anchor for
//! Tools) AND `StaticFullExposure` (codex-parity opt-in fallback for users
//! who explicitly prefer eager loading). Phase B (Story 9.7) ships
//! `MetaSearchExposure` + shared `MetaSearchEngine` infrastructure.

pub mod l1_metadata;
#[cfg(feature = "meta-search")]
pub mod meta_search;
pub mod static_full;

pub use l1_metadata::L1MetadataExposure;
#[cfg(feature = "meta-search")]
pub use meta_search::MetaSearchExposure;
pub use static_full::StaticFullExposure;
