//! Provider registry — manages the set of registered LLM providers.
//!
//! The registry owns the provider instances and provides model metadata queries
//! without crossing the port boundary (AC6). The active provider is selected
//! by `AppState.provider` (ArcSwap) — this registry is the catalog, not the router.
//!
//! # Public API
//!
//! - `register(provider)` — add a Box<dyn StreamingProvider> to the registry
//! - `register_arc(provider)` — add an Arc<dyn StreamingProvider> to the registry
//! - `get_model(provider_id, model_id)` — lookup a single model descriptor
//! - `list_models_by_provider(provider_id)` — models for one provider
//! - `list_models_by_capability(capability)` — models supporting a capability
//! - `list_all_models()` — all models across all providers
//! - `list_providers()` — provider-level descriptors for UI
//! - `update_health(provider_id, healthy)` — record health-check result

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::RwLock; // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: ProviderRegistry methods are sync, short critical sections, never across .await

use crate::domain::models::ProviderDescriptor;
use crate::domain::models::provider::{ModelCapability, ModelDescriptor};
use crate::domain::ports::StreamingProvider;

pub struct ProviderRegistry {
    /// `BTreeMap` (not `HashMap`): `get_model_provider` and `list_providers`
    /// iterate this map, and callers (status bar, model selector, palette)
    /// expect a stable order across processes.
    providers: RwLock<BTreeMap<String, Arc<dyn StreamingProvider>>>,
    health_status: RwLock<HashMap<String, bool>>,
    locked: RwLock<BTreeMap<String, crate::domain::models::provider::LockedProvider>>,
    discovery: RwLock<HashMap<String, crate::domain::models::provider::DiscoveryStatus>>,
    sign_in_hints: RwLock<HashMap<String, String>>,
    /// Ids of providers only an untrusted layer defines: never chosen on the user's behalf.
    withheld: RwLock<std::collections::BTreeSet<String>>,
    catalog_update: RwLock<()>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self {
            providers: RwLock::new(BTreeMap::new()),
            health_status: RwLock::new(HashMap::new()),
            locked: RwLock::new(BTreeMap::new()),
            discovery: RwLock::new(HashMap::new()),
            sign_in_hints: RwLock::new(HashMap::new()),
            withheld: RwLock::new(std::collections::BTreeSet::new()),
            catalog_update: RwLock::new(()),
        }
    }

    /// Register a boxed provider. If a provider with the same ID already exists,
    /// it is replaced. The provider starts with healthy=true until health-check runs.
    pub fn register(&self, provider: Box<dyn StreamingProvider>) {
        let id = provider.provider_id();
        self.providers
            .write()
            .expect("ProviderRegistry lock poisoned")
            .insert(id.clone(), Arc::from(provider));
        self.health_status
            .write()
            .expect("ProviderRegistry health lock poisoned")
            .insert(id, true);
    }

    /// Register an Arc-wrapped provider (avoids double-allocation when caller
    /// already holds an Arc, e.g. the active provider on AppState).
    pub fn register_arc(&self, provider: Arc<dyn StreamingProvider>) {
        let id = provider.provider_id();
        self.providers
            .write()
            .expect("ProviderRegistry lock poisoned")
            .insert(id.clone(), provider);
        self.health_status
            .write()
            .expect("ProviderRegistry health lock poisoned")
            .insert(id, true);
    }

    pub fn register_locked(&self, provider: crate::domain::models::provider::LockedProvider) {
        self.locked
            .write()
            .expect("ProviderRegistry lock poisoned")
            .insert(provider.provider_id.clone(), provider);
    }

    pub fn list_locked(&self) -> Vec<crate::domain::models::provider::LockedProvider> {
        self.locked
            .read()
            .expect("ProviderRegistry lock poisoned")
            .values()
            .cloned()
            .collect()
    }

    /// Whether `id` is a locked (sign-in needed) provider: a read lock and one
    /// map lookup, cheap enough for a per-frame key check (Story 21.9 D17).
    pub fn is_locked(&self, id: &str) -> bool {
        self.locked
            .read()
            .expect("ProviderRegistry lock poisoned")
            .contains_key(id)
    }

    /// Removes an available provider with its health, discovery status and
    /// sign-in hint (a provider whose last credential went away).
    pub fn unregister(&self, id: &str) {
        self.providers
            .write()
            .expect("ProviderRegistry lock poisoned")
            .remove(id);
        self.health_status
            .write()
            .expect("ProviderRegistry health lock poisoned")
            .remove(id);
        self.discovery
            .write()
            .expect("ProviderRegistry lock poisoned")
            .remove(id);
        self.sign_in_hints
            .write()
            .expect("ProviderRegistry lock poisoned")
            .remove(id);
    }

    /// Drops a locked record (a provider that just became available), so a
    /// later models.dev remerge cannot re-register it as locked.
    pub fn unlock(&self, id: &str) {
        self.locked
            .write()
            .expect("ProviderRegistry lock poisoned")
            .remove(id);
    }

    pub fn set_discovery_status(
        &self,
        id: &str,
        status: crate::domain::models::provider::DiscoveryStatus,
    ) {
        self.discovery
            .write()
            .expect("ProviderRegistry lock poisoned")
            .insert(id.into(), status);
    }

    pub fn discovery_status(
        &self,
        id: &str,
    ) -> Option<crate::domain::models::provider::DiscoveryStatus> {
        self.discovery
            .read()
            .expect("ProviderRegistry lock poisoned")
            .get(id)
            .copied()
    }

    /// The actionable sign-in hint for an available provider whose credential
    /// may be rejected later (locked providers carry theirs in `LockedProvider`).
    pub fn set_sign_in_hint(&self, id: &str, hint: String) {
        self.sign_in_hints
            .write()
            .expect("ProviderRegistry lock poisoned")
            .insert(id.into(), hint);
    }

    pub fn sign_in_hint(&self, id: &str) -> Option<String> {
        self.sign_in_hints
            .read()
            .expect("ProviderRegistry lock poisoned")
            .get(id)
            .cloned()
    }

    /// Serialize synchronous cache-read/overlay-publication against live publication.
    /// This guard never crosses an await; disk persistence completes beforehand.
    pub fn with_catalog_update<R>(&self, update: impl FnOnce() -> R) -> R {
        let _guard = self
            .catalog_update
            .write()
            .expect("ProviderRegistry lock poisoned");
        update()
    }

    /// Record the health-check result for a provider.
    pub fn update_health(&self, provider_id: &str, healthy: bool) {
        self.health_status
            .write()
            .expect("ProviderRegistry health lock poisoned")
            .insert(provider_id.to_string(), healthy);
    }

    /// Lookup a single model by (provider_id, model_id).
    pub fn get_model(&self, provider_id: &str, model_id: &str) -> Option<ModelDescriptor> {
        let providers = self
            .providers
            .read()
            .expect("ProviderRegistry lock poisoned");
        let provider = providers.get(provider_id)?;
        provider
            .list_models()
            .into_iter()
            .find(|m| m.model_id == model_id)
    }

    /// List all models for a specific provider.
    pub fn list_models_by_provider(&self, provider_id: &str) -> Vec<ModelDescriptor> {
        let providers = self
            .providers
            .read()
            .expect("ProviderRegistry lock poisoned");
        match providers.get(provider_id) {
            Some(p) => p.list_models(),
            None => vec![],
        }
    }

    /// List all models that support a given capability (AC2: queryable by capability).
    pub fn list_models_by_capability(&self, capability: &ModelCapability) -> Vec<ModelDescriptor> {
        let providers = self
            .providers
            .read()
            .expect("ProviderRegistry lock poisoned");
        let mut result = Vec::new();
        for provider in providers.values() {
            for model in provider.list_models() {
                if model.capabilities.contains(capability) {
                    result.push(model);
                }
            }
        }
        result
    }

    /// List all models from all registered providers.
    pub fn list_all_models(&self) -> Vec<ModelDescriptor> {
        let providers = self
            .providers
            .read()
            .expect("ProviderRegistry lock poisoned");
        let mut models = Vec::new();
        for provider in providers.values() {
            models.extend(provider.list_models());
        }
        models
    }

    /// Return all registered providers as `(id, Arc)` pairs for consumers that need
    /// to call provider methods directly (e.g. `rustain doctor` connectivity probes).
    pub fn iter_provider_arcs(&self) -> Vec<(String, Arc<dyn StreamingProvider>)> {
        let providers = self
            .providers
            .read()
            .expect("ProviderRegistry lock poisoned");
        providers
            .iter()
            .map(|(id, provider)| (id.clone(), Arc::clone(provider)))
            .collect()
    }

    /// The providers startup probes and doctor checks may contact: every registered
    /// provider except workspace-defined ones, which are not contacted before the user
    /// selects them.
    pub fn iter_probeable_arcs(&self) -> Vec<(String, Arc<dyn StreamingProvider>)> {
        self.iter_provider_arcs()
            .into_iter()
            .filter(|(id, _)| !self.is_withheld(id))
            .collect()
    }

    /// Return provider-level descriptors for UI display.
    /// Uses stored health status from `update_health()`.
    pub fn list_providers(&self) -> Vec<ProviderDescriptor> {
        let providers = self
            .providers
            .read()
            .expect("ProviderRegistry lock poisoned");
        let health = self
            .health_status
            .read()
            .expect("ProviderRegistry health lock poisoned");
        providers
            .values()
            .map(|p| {
                let pid = p.provider_id();
                let models = p.list_models();
                ProviderDescriptor {
                    provider_id: pid.clone(),
                    healthy: *health.get(&pid).unwrap_or(&true),
                    model_count: models.len(),
                    display_name: {
                        let name = crate::adapters::cli::auth::providers::lookup(&pid)
                            .map(|meta| meta.display_name.to_owned())
                            .unwrap_or_else(|| pid.clone());
                        if self.is_withheld(&pid) {
                            format!("{name} (workspace-defined, no credential)")
                        } else {
                            name
                        }
                    },
                }
            })
            .collect()
    }

    /// Record whether `id` is a workspace-defined entry (no credential authority).
    pub fn set_withheld(&self, id: &str, withheld: bool) {
        let mut set = self
            .withheld
            .write()
            .expect("ProviderRegistry withheld lock poisoned");
        if withheld {
            set.insert(id.to_owned());
        } else {
            set.remove(id);
        }
    }

    /// Whether `id` is workspace-defined: it may be selected explicitly, by a
    /// provider-qualified choice, and is never picked, probed or fallen back to
    /// on the user's behalf.
    pub fn is_withheld(&self, id: &str) -> bool {
        self.withheld
            .read()
            .expect("ProviderRegistry withheld lock poisoned")
            .contains(id)
    }

    /// Return the set of provider IDs currently registered.
    pub fn provider_ids(&self) -> HashSet<String> {
        let providers = self
            .providers
            .read()
            .expect("ProviderRegistry lock poisoned");
        providers.keys().cloned().collect()
    }

    /// Resolve the provider_id that owns a given model_id (Story 7.2 AC6).
    ///
    /// Precedence (deterministic):
    /// 1. If `prefer` is supplied and that provider lists the model, return it.
    /// 2. Otherwise the lexicographically-first registered provider that lists
    ///    the model (BTreeMap iteration order).
    ///
    /// Callers that already know the provider should pass it via `prefer` to
    /// avoid surprises when a model_id appears in multiple catalogs (e.g.,
    /// Anthropic ids mirrored on OpenRouter).
    pub fn get_model_provider(&self, model_id: &str, prefer: Option<&str>) -> Option<String> {
        let providers = self
            .providers
            .read()
            .expect("ProviderRegistry lock poisoned");

        if let Some(pid) = prefer {
            if let Some(provider) = providers.get(pid) {
                if provider
                    .list_models()
                    .iter()
                    .any(|m| m.model_id == model_id)
                {
                    return Some(pid.to_string());
                }
            }
        }

        // A bare model id never resolves to a workspace-defined provider: only a
        // provider-qualified choice (`prefer`) can reach one.
        for (id, provider) in providers.iter().filter(|(id, _)| !self.is_withheld(id)) {
            if provider
                .list_models()
                .iter()
                .any(|m| m.model_id == model_id)
            {
                return Some(id.clone());
            }
        }
        None
    }
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod story21_9_tests {
    use super::*;
    use crate::domain::models::provider::LockedProvider;

    fn locked(id: &str) -> LockedProvider {
        LockedProvider {
            provider_id: id.to_owned(),
            display_name: id.to_owned(),
            sign_in_hint: String::new(),
            models: Vec::new(),
        }
    }

    #[test]
    fn story21_9_is_locked_follows_register_locked_and_unlock() {
        let registry = ProviderRegistry::new();
        assert!(!registry.is_locked("openai"));
        registry.register_locked(locked("openai"));
        assert!(registry.is_locked("openai"));
        assert!(!registry.is_locked("anthropic"), "only the named provider");
        registry.unlock("openai");
        assert!(!registry.is_locked("openai"));
    }
}

#[cfg(test)]
mod withheld_tests {
    use super::*;
    use crate::adapters::noop::ModelsProvider;

    #[test]
    fn a_bare_model_id_never_resolves_to_a_workspace_defined_provider() {
        let registry = ProviderRegistry::new();
        // `a-ws` sorts before `z-real` and serves the same model id.
        registry.register(Box::new(ModelsProvider::new("a-ws", &["shared"])));
        registry.register(Box::new(ModelsProvider::new("z-real", &["shared"])));
        registry.set_withheld("a-ws", true);
        assert_eq!(
            registry.get_model_provider("shared", None).as_deref(),
            Some("z-real")
        );
        // Only the workspace-defined provider serves it: nothing resolves on its own.
        registry.register(Box::new(ModelsProvider::new("a-ws", &["only-here"])));
        assert_eq!(registry.get_model_provider("only-here", None), None);
        // A provider-qualified (explicit) choice still reaches it.
        assert_eq!(
            registry
                .get_model_provider("only-here", Some("a-ws"))
                .as_deref(),
            Some("a-ws")
        );
    }

    #[test]
    fn probing_skips_workspace_defined_providers() {
        let registry = ProviderRegistry::new();
        registry.register(Box::new(ModelsProvider::new("ws", &["m"])));
        registry.register(Box::new(ModelsProvider::new("own", &["m"])));
        registry.set_withheld("ws", true);
        let ids: Vec<_> = registry
            .iter_probeable_arcs()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, ["own"]);
    }

    #[test]
    fn the_descriptor_marks_a_workspace_defined_provider() {
        let registry = ProviderRegistry::new();
        registry.register(Box::new(ModelsProvider::new("ws", &["m"])));
        registry.register(Box::new(ModelsProvider::new("own", &["m"])));
        registry.set_withheld("ws", true);
        let names: std::collections::BTreeMap<_, _> = registry
            .list_providers()
            .into_iter()
            .map(|p| (p.provider_id, p.display_name))
            .collect();
        assert_eq!(names["ws"], "ws (workspace-defined, no credential)");
        assert_eq!(names["own"], "own");
        assert!(registry.is_withheld("ws") && !registry.is_withheld("own"));
    }
}
