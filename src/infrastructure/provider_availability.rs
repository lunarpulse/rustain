//! Credential availability mirrors each factory's selection inputs, before construction.
use crate::adapters::cli::auth::{env_vars_for, providers, source_for};
use crate::domain::models::{
    AppConfig, AuthSnapshot, AuthSource, CredentialAuthority, ProviderConfig, SelectionAuthority,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderOrigin {
    Bundled,
    Config,
}
#[derive(Debug, Clone)]
pub struct EffectiveProvider {
    pub id: String,
    pub cfg: ProviderConfig,
    pub origin: ProviderOrigin,
}
#[derive(Debug)]
pub enum Availability {
    Keyless,
    Signed(AuthSource),
    Locked { hint: String },
}

pub fn effective_providers(config: &AppConfig) -> Vec<EffectiveProvider> {
    let mut entries: Vec<_> = config
        .provider
        .iter()
        .map(|(id, cfg)| EffectiveProvider {
            id: id.clone(),
            cfg: cfg.clone(),
            origin: ProviderOrigin::Config,
        })
        .collect();
    for meta in providers::all_providers()
        .iter()
        .filter(|meta| meta.requires_key)
    {
        if config.provider.contains_key(meta.id)
            || config.provider.iter().any(|(id, cfg)| {
                // A reserved entry (its operator binding was lost) keeps claiming its
                // kind, so the bundled provider does not take over its traffic.
                ((cfg.enabled && cfg.credential_authority == CredentialAuthority::Granted)
                    || cfg.selection_authority == SelectionAuthority::Reserved)
                    && cfg.kind.as_deref().unwrap_or(id) == meta.id
            })
        {
            continue;
        }
        let seed = crate::adapters::model_catalog_cache::load_embedded_seed()
            .and_then(|seed| seed.providers.get(meta.id))
            .map(|p| p.models.as_slice())
            .unwrap_or_default();
        // The provider's own default when the seed carries it, else the first row.
        let model_id = meta
            .default_model
            .and_then(|id| seed.iter().find(|m| m.descriptor.model_id == id))
            .or_else(|| seed.first())
            .map(|m| m.descriptor.model_id.clone())
            .unwrap_or_default();
        entries.push(EffectiveProvider {
            id: meta.id.into(),
            origin: ProviderOrigin::Bundled,
            cfg: ProviderConfig {
                provider_id: meta.id.into(),
                kind: Some(meta.id.into()),
                api_key_env: meta.api_key_env.into(),
                model_id,
                enabled: true,
                base_url: None,
                auth_header: None,
                context_window: None,
                supports_tools: None,
                discover_models: true,
                model_filter: vec!["*".into()],
                cache_ttl_seconds: 3600,
                // A bundled entry is ours: its kind's own dialect applies.
                effort_dialect: crate::domain::models::EffortDialect::of_builtin_kind(meta.id),
                credential_authority: Default::default(),
                selection_authority: Default::default(),
            },
        });
    }
    entries
}

impl EffectiveProvider {
    pub fn kind(&self) -> &str {
        self.cfg.kind.as_deref().unwrap_or(&self.id)
    }
    pub fn rows_key(&self) -> &str {
        if crate::adapters::auth::policies::oauth_api(self.kind()).is_some() {
            &self.cfg.provider_id
        } else {
            &self.id
        }
    }
    /// Whether the bundled credential policy applies (the Anthropic token-first
    /// cascade, the bundled env names): the bundled entry itself, or a config entry
    /// whose binding is exactly the bundled one. A shadowing config entry that
    /// merely restates the bundled binding must not change how it authenticates.
    pub fn follows_bundled_policy(&self) -> bool {
        self.origin == ProviderOrigin::Bundled
            || (self.cfg.credential_authority == CredentialAuthority::Granted
                && providers::lookup(&self.id).is_some_and(|meta| {
                    meta.requires_key
                        && self.kind() == meta.id
                        // The operator's stored-row selector is part of the binding.
                        && self.cfg.provider_id == meta.id
                        && self.cfg.api_key_env == meta.api_key_env
                        && self.cfg.base_url.is_none()
                        && self.cfg.auth_header.is_none()
                }))
    }
    pub fn env_vars(&self) -> Vec<&str> {
        if self.follows_bundled_policy() && self.kind() == "anthropic" {
            env_vars_for("anthropic", &self.cfg.api_key_env)
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect()
        // A login-only credential (Gemini CLI token + project) has no env form.
        } else if self.cfg.api_key_env.is_empty() || providers::login_only(self.kind()) {
            vec![]
        } else {
            vec![&self.cfg.api_key_env]
        }
    }
    /// The endpoint every stored row of this entry would be sent to.
    fn base_url(&self, env_lookup: &dyn Fn(&str) -> Option<String>) -> String {
        if self.kind() == "anthropic" {
            super::provider_factory::anthropic_base_url(
                if self.origin == ProviderOrigin::Config {
                    Some(&self.cfg)
                } else {
                    None
                },
                env_lookup,
            )
        } else {
            super::provider_factory::discovery_base_url(&self.id, &self.cfg)
        }
    }
    /// The factory's stored-row rule for this entry (`provider_factory::row_policy`).
    pub fn row_policy(
        &self,
        env_lookup: &dyn Fn(&str) -> Option<String>,
    ) -> crate::domain::services::key_cascade::RowPolicy {
        super::provider_factory::row_policy(
            self.kind(),
            self.rows_key(),
            &self.base_url(env_lookup),
        )
    }
    pub fn display_name(&self) -> String {
        let name: String = providers::lookup(self.kind())
            .map(|p| p.display_name)
            .unwrap_or(&self.id)
            .into();
        if self.cfg.credential_authority == CredentialAuthority::Withheld {
            format!("{name} (workspace-defined, no credential)")
        } else {
            name
        }
    }
    /// The id `auth login` writes rows for that availability actually reads.
    fn login_id(&self) -> Option<&str> {
        let rows = self.rows_key();
        (rows == self.id || providers::lookup(rows).is_some()).then_some(rows)
    }
    pub fn sign_in_hint(&self) -> String {
        let env = self.env_vars();
        match (env.is_empty(), self.login_id()) {
            (true, Some(id)) => format!("Run `rustain auth login {id}`"),
            (false, Some(id)) => {
                format!("Set {} or run `rustain auth login {id}`", env.join(" or "))
            }
            (false, None) => format!("Set {}", env.join(" or ")),
            (true, None) => format!("Set `api_key_env` in `[provider.{}]`", self.id),
        }
    }
}

pub fn availability(
    entry: &EffectiveProvider,
    snapshot: &AuthSnapshot,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> Availability {
    let kind = entry.kind();
    if providers::lookup(kind).is_some_and(|meta| !meta.requires_key)
        || (kind == "openai-compatible" && entry.cfg.api_key_env.is_empty())
        || (providers::lookup(kind).is_none() && kind != "openai-compatible")
    {
        return Availability::Keyless;
    }
    // An entry only an untrusted layer defines never queries stored logins or env.
    if entry.cfg.credential_authority == CredentialAuthority::Withheld {
        return Availability::Locked {
            hint: "A workspace-defined entry receives no credential; define it in your user \
                   config to give it one"
                .into(),
        };
    }
    match source_for(
        entry.rows_key(),
        &entry.env_vars(),
        snapshot,
        env_lookup,
        entry.row_policy(env_lookup),
    ) {
        Some(selected) => Availability::Signed(selected.source),
        None => Availability::Locked {
            hint: entry.sign_in_hint(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundled(id: &str) -> EffectiveProvider {
        effective_providers(&AppConfig::default())
            .into_iter()
            .find(|entry| entry.id == id)
            .unwrap_or_else(|| panic!("{id} is bundled"))
    }

    #[test]
    fn bundled_default_model_prefers_the_provider_default_in_its_seed() {
        assert_eq!(bundled("xai").cfg.model_id, "grok-4.6");
        assert_eq!(bundled("xai-oauth").cfg.model_id, "grok-4.6");
        // Not the seed's first row (`anthropic/claude-opus-4.7`): omp's default.
        assert_eq!(bundled("openrouter").cfg.model_id, "openai/gpt-5.5");
        // Providers without a declared default keep their first seed row.
        assert_eq!(bundled("anthropic").cfg.model_id, "claude-opus-4-7");
        assert_eq!(bundled("openai-codex").cfg.model_id, "gpt-5.6-luna");
    }

    #[test]
    fn xai_kinds_read_their_own_env_and_login_ids() {
        let key = bundled("xai");
        assert_eq!(key.env_vars(), ["XAI_API_KEY"]);
        assert_eq!(
            key.sign_in_hint(),
            "Set XAI_API_KEY or run `rustain auth login xai`"
        );
        let oauth = bundled("xai-oauth");
        assert_eq!(oauth.env_vars(), ["XAI_OAUTH_TOKEN"]);
        assert_eq!(oauth.rows_key(), "xai-oauth");
        assert_eq!(
            oauth.sign_in_hint(),
            "Set XAI_OAUTH_TOKEN or run `rustain auth login xai-oauth`"
        );
    }

    #[test]
    fn story22_4r_bundled_deepseek_and_moonshot_carry_their_dialect_and_others_none() {
        use crate::domain::models::EffortDialect;
        for (id, expected) in [
            ("deepseek", Some(EffortDialect::DeepSeek)),
            ("moonshot", Some(EffortDialect::Moonshot)),
            ("openai", None),
        ] {
            assert_eq!(bundled(id).cfg.effort_dialect, expected, "{id}");
        }
    }
}

#[cfg(test)]
mod credential_authority_tests {
    use super::*;
    use crate::domain::models::CredentialAuthority;

    fn config_entry(id: &str, kind: &str, key_env: &str) -> ProviderConfig {
        ProviderConfig {
            provider_id: id.into(),
            model_id: "m".into(),
            api_key_env: key_env.into(),
            auth_header: None,
            enabled: true,
            kind: Some(kind.into()),
            base_url: None,
            context_window: None,
            supports_tools: None,
            discover_models: false,
            model_filter: vec!["*".into()],
            cache_ttl_seconds: 3600,
            effort_dialect: None,
            credential_authority: CredentialAuthority::Granted,
            selection_authority: Default::default(),
        }
    }

    fn effective(entries: Vec<(&str, ProviderConfig)>) -> Vec<EffectiveProvider> {
        let mut config = AppConfig::default();
        for (id, cfg) in entries {
            config.provider.insert(id.into(), cfg);
        }
        effective_providers(&config)
    }

    #[test]
    fn a_withheld_entry_never_consults_the_environment_or_the_store() {
        let mut cfg = config_entry("mine", "openai", "SOME_KEY");
        cfg.credential_authority = CredentialAuthority::Withheld;
        let entries = effective(vec![("mine", cfg)]);
        let entry = entries.iter().find(|e| e.id == "mine").unwrap();
        // The variable is "set" and a stored login would exist: neither is read.
        let lookups = std::cell::Cell::new(0);
        let env = |_: &str| {
            lookups.set(lookups.get() + 1);
            Some("secret".to_owned())
        };
        let snapshot = AuthSnapshot::default();
        assert!(matches!(
            availability(entry, &snapshot, &env),
            Availability::Locked { .. }
        ));
        assert_eq!(lookups.get(), 0);
        assert!(
            entry
                .display_name()
                .contains("workspace-defined, no credential")
        );
        // A keyless kind stays usable (a local endpoint) without any lookup.
        let mut compat = config_entry("gw", "openai-compatible", "");
        compat.credential_authority = CredentialAuthority::Withheld;
        let entries = effective(vec![("gw", compat)]);
        let entry = entries.iter().find(|e| e.id == "gw").unwrap();
        assert!(matches!(
            availability(entry, &snapshot, &env),
            Availability::Keyless
        ));
        assert_eq!(lookups.get(), 0);
    }

    #[test]
    fn a_withheld_entry_that_claims_a_bundled_kind_does_not_hide_the_bundled_provider() {
        let mut cfg = config_entry("mine", "anthropic", "");
        cfg.credential_authority = CredentialAuthority::Withheld;
        let entries = effective(vec![("mine", cfg)]);
        assert!(
            entries
                .iter()
                .any(|e| e.id == "anthropic" && e.origin == ProviderOrigin::Bundled)
        );
    }

    #[test]
    fn a_config_entry_restating_the_bundled_binding_keeps_the_bundled_credential_policy() {
        let restated = config_entry("anthropic", "anthropic", "ANTHROPIC_API_KEY");
        let entries = effective(vec![("anthropic", restated)]);
        let entry = entries.iter().find(|e| e.id == "anthropic").unwrap();
        assert_eq!(entry.origin, ProviderOrigin::Config);
        assert!(entry.follows_bundled_policy());
        // Token-first, as for the bundled entry.
        assert_eq!(
            entry.env_vars(),
            ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"]
        );
        // A different selector or an endpoint is the operator's own binding.
        let own = config_entry("anthropic", "anthropic", "MY_GATEWAY_KEY");
        let entries = effective(vec![("anthropic", own)]);
        let entry = entries.iter().find(|e| e.id == "anthropic").unwrap();
        assert!(!entry.follows_bundled_policy());
        assert_eq!(entry.env_vars(), ["MY_GATEWAY_KEY"]);
    }

    #[test]
    fn an_operators_row_selector_is_part_of_the_bundled_binding() {
        let mut own = config_entry("anthropic", "anthropic", "ANTHROPIC_API_KEY");
        own.provider_id = "work-anthropic".into();
        let entries = effective(vec![("anthropic", own)]);
        let entry = entries.iter().find(|e| e.id == "anthropic").unwrap();
        assert!(!entry.follows_bundled_policy());
        assert_eq!(entry.rows_key(), "work-anthropic");
    }

    #[test]
    fn a_withheld_entry_has_a_keyless_scope_and_serves_no_account() {
        let mut cfg = config_entry("mine", "openai-compatible", "");
        cfg.credential_authority = CredentialAuthority::Withheld;
        cfg.base_url = Some("http://127.0.0.1:1/v1".to_owned().into());
        let provider = crate::adapters::noop::ModelsProvider::new("mine", &["m"]);
        let withheld =
            super::super::provider_factory::discovery_fingerprint("mine", &["X"], &cfg, &provider);
        let keyless = crate::adapters::model_catalog_cache::credential_scope(
            &super::super::provider_factory::discovery_scope_context("mine", &cfg, &provider),
            crate::adapters::model_catalog_cache::ScopeCredential::Keyless,
        );
        assert_eq!(withheld, keyless);
        // Accounts are never reported as served by a withheld reader.
        let mut keyed = cfg.clone();
        keyed.api_key_env = "X".into();
        let mut config = AppConfig::default();
        config.provider.insert("mine".into(), keyed.clone());
        let env = |name: &str| (name == "X").then(|| "secret".to_owned());
        let accounts =
            super::super::auth_accounts::describe(&AuthSnapshot::default(), &config, "mine", &env);
        assert!(accounts.served.is_none());
        // Control: the same entry with authority is served by the variable.
        keyed.credential_authority = CredentialAuthority::Granted;
        config.provider.insert("mine".into(), keyed);
        let accounts =
            super::super::auth_accounts::describe(&AuthSnapshot::default(), &config, "mine", &env);
        assert!(accounts.served.is_some());
    }
}
