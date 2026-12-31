//! The A2A provider fills the capability-provider slot and the composite toolset composes it.
//! This reads adapter source, so it lives here and not in the domain's unit tests.

#[test]
fn a2a_cpa_slot_is_filled_and_composed() {
    let provider = include_str!("../src/adapters/a2a/provider.rs");
    assert!(provider.contains("impl CapabilityProvider for A2aProvider"));
    assert!(provider.contains("fn protocol(&self) -> &str"));
    assert!(provider.contains("\"a2a\""));
    assert!(provider.contains("17.4b"));

    let composite = include_str!("../src/adapters/composite_toolset_adapter.rs");
    assert!(composite.contains("a2a_provider: std::sync::OnceLock"));
    assert!(composite.contains("pub fn set_a2a_provider"));
    assert!(composite.contains("discover_and_register_all(a2a_provider.as_ref(), \"a2a\")"));
}
