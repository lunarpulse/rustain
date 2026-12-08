//! Access-token supply with crash-safe, single-flight refresh
//! (ADR-23-11-01 A5 / R2-08, second-R2 public-client refresh replay).
//!
//! Under the cross-process lease: reread, adopt a newer valid rotation, durably
//! mark the unchanged row *pending before sending*, then publish a validated
//! replacement (different, non-empty refresh token plus a valid access token) by
//! compare-and-replace. Anything uncertain leaves the row pending: the spent
//! refresh token is never sent again and the next step is a fresh sign-in.

use super::approval::Approval;
use super::store::{Grant, GrantStatus, LEASE_WAIT, Store, sha256_hex};
use super::wire::{self, TokenOutcome};
use super::{Refusal, Secret};

/// Seconds before expiry at which an access token is treated as stale.
const SKEW: u64 = 15;

pub(crate) fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn fresh(grant: &Grant) -> bool {
    grant.status == GrantStatus::Active
        && !grant.access_token.is_empty()
        && grant.expires_at > now() + SKEW
}

/// The bearer to send on a new connection, refreshing a stale grant once.
pub(crate) async fn access_token(
    store: &Store,
    approval: &Approval,
    revision: &str,
    client: &reqwest13::Client,
    recheck: &(dyn Fn() -> Result<(), Refusal> + Sync),
) -> Result<Secret, Refusal> {
    let key = approval.grant_key();
    // A fresh grant needs no lock (but only under the current authority).
    match store.read(&key)? {
        None => return Err(Refusal::SignInRequired),
        Some(grant)
            if fresh(&grant) && grant.authority == revision && !grant.scope.trim().is_empty() =>
        {
            return Ok(Secret::new(grant.access_token.clone()));
        }
        // A pending row may be another live caller's refresh in flight: only the
        // lease holder can tell it from a crashed one, so decide under the lease.
        Some(_) => {}
    }
    let lease = store.lease(&key, LEASE_WAIT).await?;
    let Some(current) = store.read(&key)? else {
        return Err(Refusal::SignInRequired);
    };
    // Another process may have rotated while we waited: adopt it.
    // A record issued under another authority revision is never used, refreshed
    // or sent to the (possibly changed) token endpoint.
    if current.authority != revision {
        return Err(Refusal::Authority);
    }
    // A row with no granted scope never authorizes anything.
    if current.scope.trim().is_empty() {
        return Err(Refusal::ReauthorizationRequired);
    }
    if fresh(&current) {
        // A waiter that adopts another caller's rotation revalidates the
        // authority revision first: it may have changed while it waited.
        recheck()?;
        return Ok(Secret::new(current.access_token.clone()));
    }
    if current.status != GrantStatus::Active {
        return Err(Refusal::ReauthorizationRequired);
    }
    let (Some(spent), true) = (current.refresh_token.clone(), approval.refresh) else {
        // Not qualified for refresh (or none stored): sign in again.
        return Err(Refusal::ReauthorizationRequired);
    };
    // Durable intent before the request leaves.
    let mut pending = Grant::new(&key, GrantStatus::Pending);
    pending.access_token = current.access_token.clone();
    pending.expires_at = current.expires_at;
    pending.refresh_token = Some(spent.clone());
    pending.pending_spent = Some(sha256_hex(&[spent.as_bytes()]));
    pending.scope = current.scope.clone();
    pending.authority = revision.to_owned();
    store.cas(&lease, Some(current.generation), pending)?;
    let pending_generation = current.generation + 1;

    // Revalidate the protected authority under the lease, immediately before
    // the spent token could leave. A change restores the row untouched.
    if let Err(refusal) = recheck() {
        let mut restored = Grant::new(&key, GrantStatus::Active);
        restored.access_token = current.access_token.clone();
        restored.expires_at = current.expires_at;
        restored.refresh_token = Some(spent);
        restored.scope = current.scope.clone();
        restored.authority = revision.to_owned();
        let _ = store.cas(&lease, Some(pending_generation), restored);
        return Err(refusal);
    }
    let resource = approval.resource.as_str();
    let outcome = wire::token_request(
        client,
        &approval.token_endpoint,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &spent),
            ("client_id", &approval.client_id),
            ("resource", resource),
        ],
    )
    .await;

    match outcome {
        TokenOutcome::Success(token) => {
            // The replacement must differ from the spent token and from the new
            // access token (a refresh credential is never a bearer), and the
            // new access token must not be the spent refresh token.
            let replacement = token
                .refresh_token
                .clone()
                .filter(|next| *next != spent && *next != token.access_token);
            let scope = if token.access_token == spent {
                None
            } else {
                refresh_scope(&current.scope, token.scope.as_deref(), &approval.scopes)
            };
            let (Some(replacement), Some(scope)) = (replacement, scope) else {
                // Missing, unchanged or escalated: uncertain. Stay pending.
                return Err(Refusal::ReauthorizationRequired);
            };
            let mut next = Grant::new(&key, GrantStatus::Active);
            next.access_token = token.access_token.clone();
            next.expires_at = now() + token.expires_in;
            next.refresh_token = Some(replacement);
            next.scope = scope;
            next.authority = revision.to_owned();
            let bearer = Secret::new(token.access_token.clone());
            match store.cas(&lease, Some(pending_generation), next) {
                Ok(()) => Ok(bearer),
                // The commit failed or was displaced: nothing is used.
                Err(_) => Err(Refusal::ReauthorizationRequired),
            }
        }
        TokenOutcome::Definitive => {
            // Refuse only the unchanged row this attempt marked.
            let mut refused = Grant::new(&key, GrantStatus::Refused);
            refused.authority = revision.to_owned();
            let _ = store.cas(&lease, Some(pending_generation), refused);
            Err(Refusal::ReauthorizationRequired)
        }
        TokenOutcome::NotProcessed => {
            // Known not sent or rejected without effect: restore the row.
            let mut restored = Grant::new(&key, GrantStatus::Active);
            restored.access_token = current.access_token.clone();
            restored.expires_at = current.expires_at;
            restored.refresh_token = Some(spent);
            restored.scope = current.scope.clone();
            restored.authority = revision.to_owned();
            let _ = store.cas(&lease, Some(pending_generation), restored);
            Err(Refusal::Unavailable)
        }
        TokenOutcome::Uncertain => Err(Refusal::ReauthorizationRequired),
    }
}

/// The scope a refreshed grant may carry: never wider than the scope already
/// granted (falling back to the approved set only for a record without one);
/// an omitted scope inherits it.
pub(crate) fn refresh_scope(
    current: &str,
    granted: Option<&str>,
    approved: &[String],
) -> Option<String> {
    let allowed: Vec<String> = if current.trim().is_empty() {
        approved.to_vec()
    } else {
        current
            .split(' ')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    };
    match granted {
        None => Some(allowed.join(" ")),
        Some(_) => wire::scope_within(granted, &allowed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_or_space_only_scope_is_refused_not_unrestricted() {
        let approved = vec!["read".to_owned()];
        for empty in ["", " ", "   "] {
            assert_eq!(
                refresh_scope("read", Some(empty), &approved),
                None,
                "{empty:?}"
            );
            assert_eq!(
                wire::scope_within(Some(empty), &approved),
                None,
                "{empty:?}"
            );
        }
    }

    #[test]
    fn a_refresh_never_widens_the_stored_scope() {
        let approved = vec!["read".to_owned(), "write".to_owned()];
        // Narrowed at consent; omitted scope inherits the narrow grant.
        assert_eq!(refresh_scope("read", None, &approved), Some("read".into()));
        // An explicit wider response is an escalation.
        assert_eq!(refresh_scope("read", Some("read write"), &approved), None);
        // A subset is fine; an unapproved scope is not.
        assert_eq!(
            refresh_scope("read write", Some("read"), &approved),
            Some("read".into())
        );
        assert_eq!(refresh_scope("read write", Some("admin"), &approved), None);
    }
}
