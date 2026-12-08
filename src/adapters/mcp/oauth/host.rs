//! The host-facing surface: credential selection for a new connection and the
//! explicit sign-in / status actions (ADR-23-11-01 Decision rows 5, 6, 7).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::approval::{Approvals, Effective, Verified, verify};
use super::flow::{self, Handoff, ProgramHandoff};
use super::net;
use super::refresh;
use super::store::{GrantStatus, Store};
use super::{ExclusionProof, Refusal, Secret};
use crate::domain::models::McpServerSpec;

/// Which credential a connection carries. Pinned for the connection's life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CredentialKind {
    /// The operator's static bearer, for an approved destination.
    Static,
    /// The stored OAuth grant.
    Stored,
}

/// A credential chosen for one new parent connection.
pub(crate) struct Credential {
    pub(crate) kind: CredentialKind,
    pub(crate) bearer: Secret,
    /// The anchored client the MCP transport must use (no platform trust, no
    /// proxy, no redirect, no cookies).
    pub(crate) client: reqwest13::Client,
}

pub(crate) enum Prepared {
    /// Not an OAuth-approved server: legacy behaviour is untouched.
    Unmanaged,
    Managed(Credential),
}

/// Per-server authorization status, separate from provider status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OauthStatus {
    /// Authority proved; a usable grant is stored.
    Authorized,
    /// Authority proved; the access token is stale and will be refreshed on use.
    Stale,
    /// Authority proved; no grant exists.
    SignInRequired,
    /// Authority proved; the grant is refused, uncertain or unrefreshable.
    ReauthorizationRequired,
    /// The definition or the store could not be proved: nothing is attached.
    Unproved(Refusal),
}

/// What the running host establishes once; consulted on every connection.
#[derive(Debug, Clone)]
pub struct OauthHost {
    root: PathBuf,
    effective: Option<Effective>,
    exclusion: Result<ExclusionProof, Refusal>,
    platform_env: Vec<(String, String)>,
    /// Every effective MCP server id (for static-variable collision checks).
    effective_ids: Vec<String>,
}

impl OauthHost {
    /// `profile` is the active profile's name and the absolute config object it
    /// was loaded from; `exclusion` is the proof (or refusal) from the sandbox
    /// facts; `platform_env` is the short allowlist the browser handoff gets.
    pub fn new(
        root: PathBuf,
        profile: Option<(String, PathBuf)>,
        exclusion: Result<ExclusionProof, Refusal>,
        writable_roots: Option<Vec<PathBuf>>,
        effective_ids: Vec<String>,
        platform_env: Vec<(String, String)>,
    ) -> Arc<Self> {
        // Without the effective tool-writable roots no trusted input can be
        // proved out of a tool's reach: every approved server is then refused.
        let effective = profile
            .zip(writable_roots)
            .map(|((profile, config_object), roots)| Effective {
                profile,
                config_object,
                roots,
            });
        Arc::new(Self {
            root,
            effective,
            exclusion,
            platform_env,
            effective_ids,
        })
    }

    /// Would a static bearer for `id` also reach another effective server whose
    /// token variable is the same (normalization or the shared fallback), where
    /// either side is OAuth-approved? Such a collision is refused, never sent.
    pub(crate) fn static_collides(&self, id: &str) -> bool {
        use super::super::http::token_variable;
        let Some(variable) = token_variable(id) else {
            return false;
        };
        let Ok(approvals) = Approvals::load(&self.root) else {
            return true;
        };
        if approvals.is_empty() {
            return false;
        }
        // The candidates are the effective servers **and** every protected
        // approval id, so a sibling absent from the active set is still compared.
        self.effective_ids
            .iter()
            .map(String::as_str)
            .chain(approvals.ids())
            .any(|other| {
                other != id
                    && token_variable(other).as_deref() == Some(variable.as_str())
                    && (approvals.by_id(id).is_some() || approvals.by_id(other).is_some())
            })
    }

    fn verified(&self, spec: &McpServerSpec, url: &str) -> Result<Option<Verified>, Refusal> {
        let approvals = Approvals::load(&self.root)?;
        if approvals.is_empty() {
            return Ok(None);
        }
        // Without an effective profile an approved id is unproved (refused); an
        // id nobody approved still resolves to "not managed" first.
        match &self.effective {
            Some(effective) => verify(&approvals, spec, url, effective),
            None => {
                if approvals.by_id(&spec.id).is_some() || approvals.by_resource(url).is_some() {
                    Err(Refusal::Authority)
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// Choose the credential for a new connection to `spec` at `url`.
    ///
    /// Authority is proved first, for either kind. Then: the per-server static
    /// bearer, else the shared static bearer (both arrive as `static_token`),
    /// else the stored grant. A refusal anywhere ends the attempt; no other
    /// credential — and no anonymous request — is tried instead.
    pub(crate) async fn prepare(
        &self,
        spec: &McpServerSpec,
        url: &str,
        static_token: Option<String>,
    ) -> Result<Prepared, Refusal> {
        let Some(verified) = self.verified(spec, url)? else {
            return Ok(Prepared::Unmanaged);
        };
        let approval = &verified.approval;
        let client = net::anchored_client(&verified.anchor()?)?;
        if static_token.is_some() && self.static_collides(&spec.id) {
            return Err(Refusal::Collision);
        }
        if let Some(token) = static_token {
            if !net::valid_token(&token) {
                return Err(Refusal::Authority);
            }
            return Ok(Prepared::Managed(Credential {
                kind: CredentialKind::Static,
                bearer: Secret::new(token),
                client,
            }));
        }
        let proof = self.exclusion.as_ref().map_err(|refusal| *refusal)?;
        let store = Store::open(&self.root, proof, false)?.ok_or(Refusal::SignInRequired)?;
        let recheck = || -> Result<(), Refusal> {
            let again = self.verified(spec, url)?.ok_or(Refusal::Authority)?;
            if again.revision == verified.revision {
                Ok(())
            } else {
                Err(Refusal::Authority)
            }
        };
        let bearer =
            refresh::access_token(&store, approval, &verified.revision, &client, &recheck).await?;
        Ok(Prepared::Managed(Credential {
            kind: CredentialKind::Stored,
            bearer,
            client,
        }))
    }

    /// A stdio child must not be launched while stored grants exist and the
    /// children cannot be proved unable to read them.
    pub fn guard_child_spawn(&self) -> Result<(), Refusal> {
        if self.exclusion.is_ok() {
            return Ok(());
        }
        if crate::adapters::child_env::grants_present(&self.root) {
            Err(Refusal::Exclusion)
        } else {
            Ok(())
        }
    }

    /// The explicit foreground sign-in for `spec`.
    pub async fn login(
        &self,
        spec: &McpServerSpec,
        url: &str,
        cancel: CancellationToken,
        deadline: Duration,
    ) -> Result<(), Refusal> {
        let verified = self.verified(spec, url)?.ok_or(Refusal::Authority)?;
        let program = verified.approval.handoff.clone().ok_or(Refusal::Handoff)?;
        super::fsx::outside_roots(&program, &verified.roots).map_err(|_| Refusal::Handoff)?;
        let handoff = ProgramHandoff::new(program, self.platform_env.clone());
        self.login_with(spec, url, &handoff, cancel, deadline).await
    }

    pub(crate) async fn login_with(
        &self,
        spec: &McpServerSpec,
        url: &str,
        handoff: &dyn Handoff,
        cancel: CancellationToken,
        deadline: Duration,
    ) -> Result<(), Refusal> {
        let proof = self.exclusion.as_ref().map_err(|refusal| *refusal)?;
        let verified = self.verified(spec, url)?.ok_or(Refusal::Authority)?;
        let store = Store::open(&self.root, proof, true)?.ok_or(Refusal::Storage)?;
        let key = verified.approval.grant_key();
        let recheck = || -> Result<(), Refusal> {
            let again = self.verified(spec, url)?.ok_or(Refusal::Authority)?;
            if again.approval.grant_key() == key && again.revision == verified.revision {
                Ok(())
            } else {
                Err(Refusal::Authority)
            }
        };
        flow::login(
            &store,
            &verified.approval,
            &verified.revision,
            &verified.anchor()?,
            handoff,
            cancel,
            deadline,
            &recheck,
        )
        .await
    }

    /// Authorization status for one server, without any network request.
    pub fn status(&self, spec: &McpServerSpec, url: &str) -> Option<OauthStatus> {
        let verified = match self.verified(spec, url) {
            Ok(Some(verified)) => verified,
            Ok(None) => return None,
            Err(refusal) => return Some(OauthStatus::Unproved(refusal)),
        };
        let Ok(proof) = self.exclusion.as_ref() else {
            return Some(OauthStatus::Unproved(Refusal::Exclusion));
        };
        let store = match Store::open(&self.root, proof, false) {
            Ok(Some(store)) => store,
            Ok(None) => return Some(OauthStatus::SignInRequired),
            Err(refusal) => return Some(OauthStatus::Unproved(refusal)),
        };
        let approval = &verified.approval;
        Some(match store.read(&approval.grant_key()) {
            Ok(None) => OauthStatus::SignInRequired,
            Ok(Some(grant)) if grant.authority != verified.revision => {
                OauthStatus::Unproved(Refusal::Authority)
            }
            Ok(Some(grant)) if grant.scope.trim().is_empty() => {
                OauthStatus::ReauthorizationRequired
            }
            Ok(Some(grant)) => match grant.status {
                GrantStatus::Active if grant.expires_at > refresh::now() + 15 => {
                    OauthStatus::Authorized
                }
                GrantStatus::Active if approval.refresh && grant.refresh_token.is_some() => {
                    OauthStatus::Stale
                }
                _ => OauthStatus::ReauthorizationRequired,
            },
            Err(refusal) => OauthStatus::Unproved(refusal),
        })
    }

    /// Does this host know an approval for `id` (used to pick the HTTP URL a
    /// CLI action acts on)? Never exposes the approval.
    pub fn knows(&self, id: &str) -> bool {
        Approvals::load(&self.root).is_ok_and(|approvals| approvals.by_id(id).is_some())
    }
}
