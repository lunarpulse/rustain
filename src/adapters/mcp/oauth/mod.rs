//! OAuth for MCP Streamable HTTP servers — Story 23.11, ADR-23-11-01 (revised
//! Option C), ratified by D-77 as a **loopback-only** slice.
//!
//! Everything here is behind the `mcp-oauth` cargo feature (not in `default`,
//! not in the release set) and fails closed:
//!
//! * [`approval`] — operator approvals in a protected subtree are the only
//!   authority for a destination; the effective definition must prove to be the
//!   approved one before **either** a static or a stored credential is attached.
//! * [`net`] — numeric-loopback HTTPS only, exact endpoints, one anchored client
//!   (no DNS, proxy, redirect or cookie).
//! * [`store`] / [`fsx`] — a private, child-inaccessible grant/staging/lease
//!   subtree with compare-and-replace writes.
//! * [`flow`] — the explicit foreground sign-in transaction.
//! * [`refresh`] — crash-safe single-flight refresh.
//! * [`guard`] — reflected-bearer rejection before anything is cached or shown.
//!
//! No credential is ever chosen silently: a refusal ends the attempt and only a
//! newly requested operation selects again.

pub(crate) mod approval;
pub(crate) mod flow;
pub(crate) mod fsx;
pub(crate) mod guard;
pub(crate) mod net;
pub(crate) mod refresh;
pub(crate) mod store;
pub(crate) mod wire;

mod host;
pub(crate) use host::{Credential, CredentialKind, Prepared};
pub use host::{OauthHost, OauthStatus};

use zeroize::Zeroize;

/// Why an OAuth operation ended. Every text is fixed and local: no URL,
/// challenge, body, state, code, verifier or token can appear in a status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A destination is not an approved numeric-loopback HTTPS endpoint.
    Destination,
    /// The approved trust anchor is missing, untrusted or malformed.
    TrustAnchor,
    /// The effective definition is not the operator-approved one.
    Authority,
    /// An approved destination or id is claimed by an unapproved definition.
    Collision,
    /// The protected subtree is unusable.
    Storage,
    /// Tool and stdio children cannot be proved unable to read the subtree.
    Exclusion,
    /// No grant exists for the server.
    SignInRequired,
    /// The grant is refused, expired or uncertain: sign in again.
    ReauthorizationRequired,
    /// Another process holds the refresh lease.
    Busy,
    /// The authorization server is temporarily unavailable.
    Unavailable,
    /// A peer answer was oversized, malformed, duplicated or not the approved one.
    PeerInput,
    /// A request could not be completed.
    Network,
    /// The sign-in was cancelled.
    Cancelled,
    /// The sign-in timed out.
    Timeout,
    /// No trusted browser handoff exists or it failed.
    Handoff,
    /// The callback did not match the attempt (state or issuer).
    Mismatch,
    /// The authorization server refused the grant.
    Denied,
    /// The grant changed while this attempt ran; the newer one is kept.
    Conflict,
    /// The peer echoed the request credential back; the response was discarded.
    Reflected,
    /// Internal failure.
    Internal,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Destination => {
                "OAuth refused: destination is not an approved numeric-loopback HTTPS endpoint"
            }
            Self::TrustAnchor => "OAuth refused: the approved trust anchor is unusable",
            Self::Authority => {
                "OAuth refused: this server definition is not the operator-approved one"
            }
            Self::Collision => {
                "OAuth refused: an approved destination is claimed by an unapproved definition"
            }
            Self::Storage => "OAuth refused: protected credential storage is unusable",
            Self::Exclusion => {
                "OAuth refused: tool children cannot be proved unable to read the credential store"
            }
            Self::SignInRequired => {
                "authorization required: run `rustain mcp-oauth login <server>`"
            }
            Self::ReauthorizationRequired => {
                "authorization expired or refused: run `rustain mcp-oauth login <server>` again"
            }
            Self::Busy => "OAuth refresh is in progress in another process; try again",
            Self::Unavailable => {
                "the authorization server is temporarily unavailable; the grant is kept"
            }
            Self::PeerInput => {
                "OAuth refused: a peer response was malformed, oversized or not the approved one"
            }
            Self::Network => "OAuth request failed",
            Self::Cancelled => "sign-in cancelled",
            Self::Timeout => "sign-in timed out",
            Self::Handoff => "sign-in refused: no trusted browser handoff is available",
            Self::Mismatch => "sign-in refused: the callback did not match this attempt",
            Self::Denied => "sign-in was not granted",
            Self::Conflict => "sign-in discarded: the grant changed while it ran",
            Self::Reflected => "MCP response rejected: it echoed the request credential",
            Self::Internal => "OAuth internal error",
        })
    }
}

impl std::error::Error for Refusal {}

/// A bearer or refresh token held in memory: redacted `Debug`, zeroized on drop.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Proof that tool and stdio children cannot read the protected subtree. It can
/// only be built by [`ExclusionProof::establish`]; opening a [`store::Store`]
/// requires one, so nothing is provisioned without it.
#[derive(Debug, Clone)]
pub struct ExclusionProof(());

impl ExclusionProof {
    /// Establish the proof from facts the host resolved: the sandbox is
    /// enforced for every child, the subtree is in its deny set, and no
    /// writable root overlaps or aliases the subtree.
    pub fn establish(
        root: &std::path::Path,
        writable_roots: &[std::path::PathBuf],
        sandbox_enforced: bool,
        root_denied: bool,
    ) -> Result<Self, Refusal> {
        if !sandbox_enforced || !root_denied || !root.is_absolute() {
            return Err(Refusal::Exclusion);
        }
        for writable in writable_roots {
            fsx::separate(root, writable)?;
        }
        Ok(Self(()))
    }

    #[cfg(test)]
    pub(crate) fn for_tests() -> Self {
        Self(())
    }
}

/// The digest an operator writes into an approval's `entry_digest` for
/// `[tools.config.mcp.<id>]` in the given profile text.
pub fn entry_digest(config_text: &str, id: &str) -> Result<String, Refusal> {
    approval::entry_digest_for(config_text, id)
}

static HOST: std::sync::OnceLock<std::sync::Arc<OauthHost>> = std::sync::OnceLock::new();

/// Install the process-wide host once at startup (before any MCP client is
/// built). Later calls are ignored: the first resolved authority stands.
pub fn install_host(host: std::sync::Arc<OauthHost>) {
    let _ = HOST.set(host);
}

/// The host a new MCP client binds by default, if startup installed one.
pub fn installed_host() -> Option<std::sync::Arc<OauthHost>> {
    HOST.get().cloned()
}
