//! Operator approvals: the protected authority for every OAuth destination
//! (ADR-23-11-01 A3 / R2-01, A4 / R2-04, R2-05).
//!
//! `approvals.toml` lives inside the private OAuth subtree, so no workspace,
//! forwarded definition, tool or stdio child can create or edit it. Each entry
//! approves one server id for one exact resource/issuer pair, each endpoint by
//! its exact URL, the pre-registered public client, its scopes and redirect
//! path, the pinned trust anchor and (optionally) the trusted browser handoff.
//! A static or stored credential is attached only after the *effective*
//! definition proves to be the approved one.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::Refusal;
use super::fsx::{self, Last};
use super::net::LoopbackHttps;
use super::store::{authority_key, sha256_hex};
use crate::domain::models::{McpServerSource, McpServerSpec, McpTransport};

const MAX_APPROVALS_BYTES: u64 = 64 * 1024;
const MAX_ENTRIES: usize = 16;
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_ANCHOR_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IssMode {
    /// The issuer advertises `authorization_response_iss_parameter_supported`.
    Advertised,
    /// It does not; the callback path itself separates issuers.
    Absent,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    version: u32,
    #[serde(default)]
    server: Vec<RawEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    id: String,
    profile: String,
    config_object: PathBuf,
    entry_digest: String,
    resource: String,
    prm_url: String,
    issuer: String,
    issuer_metadata_url: String,
    authorization_endpoint: String,
    token_endpoint: String,
    client_id: String,
    scopes: Vec<String>,
    redirect_path: String,
    iss_mode: IssMode,
    trust_anchor: PathBuf,
    #[serde(default)]
    handoff: Option<PathBuf>,
    #[serde(default)]
    refresh: bool,
}

/// One approved server, with every destination already proven numeric loopback.
#[derive(Clone)]
pub(crate) struct Approval {
    pub(crate) id: String,
    pub(crate) profile: String,
    pub(crate) config_object: PathBuf,
    pub(crate) entry_digest: String,
    pub(crate) resource: LoopbackHttps,
    pub(crate) prm_url: LoopbackHttps,
    pub(crate) issuer: LoopbackHttps,
    pub(crate) issuer_metadata_url: LoopbackHttps,
    pub(crate) authorization_endpoint: LoopbackHttps,
    pub(crate) token_endpoint: LoopbackHttps,
    pub(crate) client_id: String,
    pub(crate) scopes: Vec<String>,
    pub(crate) redirect_path: String,
    pub(crate) iss_mode: IssMode,
    pub(crate) trust_anchor: PathBuf,
    pub(crate) handoff: Option<PathBuf>,
    pub(crate) refresh: bool,
}

impl std::fmt::Debug for Approval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Approval")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

fn plain(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/'))
}

impl Approval {
    fn from_raw(raw: RawEntry) -> Result<Self, Refusal> {
        let scopes_ok = !raw.scopes.is_empty()
            && raw.scopes.len() <= 8
            && raw.scopes.iter().all(|scope| plain(scope));
        let redirect_ok = raw.redirect_path.starts_with("/callback/")
            && raw.redirect_path.len() <= 128
            && raw
                .redirect_path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
            && !raw.redirect_path.contains("..")
            && !raw.redirect_path.contains("//");
        let digest_ok = raw.entry_digest.len() == 64
            && raw
                .entry_digest
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
        if !plain(&raw.id)
            || !plain(&raw.profile)
            || !plain(&raw.client_id)
            || !scopes_ok
            || !redirect_ok
            || !digest_ok
            || !raw.config_object.is_absolute()
            || !raw.trust_anchor.is_absolute()
            || raw.handoff.as_ref().is_some_and(|path| !path.is_absolute())
        {
            return Err(Refusal::Authority);
        }
        let parse = |value: &str| LoopbackHttps::parse(value).map_err(|_| Refusal::Authority);
        Ok(Self {
            resource: parse(&raw.resource)?,
            prm_url: parse(&raw.prm_url)?,
            issuer: parse(&raw.issuer)?,
            issuer_metadata_url: parse(&raw.issuer_metadata_url)?,
            authorization_endpoint: parse(&raw.authorization_endpoint)?,
            token_endpoint: parse(&raw.token_endpoint)?,
            id: raw.id,
            profile: raw.profile,
            config_object: raw.config_object,
            entry_digest: raw.entry_digest,
            client_id: raw.client_id,
            scopes: raw.scopes,
            redirect_path: raw.redirect_path,
            iss_mode: raw.iss_mode,
            trust_anchor: raw.trust_anchor,
            handoff: raw.handoff,
            refresh: raw.refresh,
        })
    }

    /// The key every grant for this approval is stored under.
    pub(crate) fn grant_key(&self) -> String {
        authority_key(
            &self.id,
            self.resource.as_str(),
            self.issuer.as_str(),
            &self.client_id,
            &self.scopes,
        )
    }

    pub(crate) fn scope_string(&self) -> String {
        self.scopes.join(" ")
    }

    /// The protected authority revision: a digest over **every** security-relevant
    /// approval field, including the trust anchor's bytes. A grant and every
    /// in-flight attempt is bound to it; any change fences both.
    pub(crate) fn revision(&self, anchor: &[u8]) -> String {
        let anchor_digest = sha256_hex(&[anchor]);
        let config_object = self.config_object.to_string_lossy();
        let trust_anchor = self.trust_anchor.to_string_lossy();
        let handoff = self
            .handoff
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let scopes = self.scopes.join(" ");
        let mode = format!("{:?}", self.iss_mode);
        let refresh = if self.refresh { "1" } else { "0" };
        sha256_hex(&[
            b"rustain-mcp-oauth-authority-v2",
            self.id.as_bytes(),
            self.profile.as_bytes(),
            config_object.as_bytes(),
            self.entry_digest.as_bytes(),
            self.resource.as_str().as_bytes(),
            self.prm_url.as_str().as_bytes(),
            self.issuer.as_str().as_bytes(),
            self.issuer_metadata_url.as_str().as_bytes(),
            self.authorization_endpoint.as_str().as_bytes(),
            self.token_endpoint.as_str().as_bytes(),
            self.client_id.as_bytes(),
            scopes.as_bytes(),
            self.redirect_path.as_bytes(),
            mode.as_bytes(),
            trust_anchor.as_bytes(),
            anchor_digest.as_bytes(),
            handoff.as_bytes(),
            refresh.as_bytes(),
        ])
    }

    /// The trust-anchor bytes, read once from a trusted file outside every
    /// tool-writable root. The same bytes are hashed into the revision and
    /// parsed for TLS, so what was authorized is what is trusted.
    pub(crate) fn anchor_bytes(&self, roots: &[PathBuf]) -> Result<Vec<u8>, Refusal> {
        fsx::outside_roots(&self.trust_anchor, roots).map_err(|_| Refusal::TrustAnchor)?;
        fsx::read_trusted_file(&self.trust_anchor, MAX_ANCHOR_BYTES)
            .map_err(|_| Refusal::TrustAnchor)
    }
}

/// All approvals, loaded from the protected subtree.
#[derive(Debug, Default)]
pub(crate) struct Approvals {
    entries: Vec<Approval>,
}

impl Approvals {
    /// Load `<root>/approvals.toml`. Absent file: no approvals (every OAuth
    /// feature is then inert and legacy behaviour is untouched).
    pub(crate) fn load(root: &Path) -> Result<Self, Refusal> {
        let path = root.join("approvals.toml");
        let Some(file) = fsx::walk(&path, Some(root), Last::PrivateFile)? else {
            return Ok(Self::default());
        };
        let bytes = fsx::read_held(file, MAX_APPROVALS_BYTES)?;
        let text = std::str::from_utf8(&bytes).map_err(|_| Refusal::Authority)?;
        let raw: RawFile = toml::from_str(text).map_err(|_| Refusal::Authority)?;
        if raw.version != 1 || raw.server.len() > MAX_ENTRIES {
            return Err(Refusal::Authority);
        }
        let entries = raw
            .server
            .into_iter()
            .map(Approval::from_raw)
            .collect::<Result<Vec<_>, _>>()?;
        // Distinct ids; and distinct callback paths across every approval so a
        // different issuer's path is never reachable for this client (R2-06).
        for (index, entry) in entries.iter().enumerate() {
            for other in &entries[index + 1..] {
                if entry.id == other.id || entry.redirect_path == other.redirect_path {
                    return Err(Refusal::Authority);
                }
            }
        }
        Ok(Self { entries })
    }

    /// Every protected approval id.
    pub(crate) fn ids(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.id.as_str())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn by_id(&self, id: &str) -> Option<&Approval> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    /// An approved destination claimed by a definition with a different id.
    pub(crate) fn by_resource(&self, url: &str) -> Option<&Approval> {
        self.entries
            .iter()
            .find(|entry| entry.resource.as_str() == url)
    }
}

/// What the running host says about the effective configuration.
#[derive(Clone, Debug)]
pub(crate) struct Effective {
    pub(crate) profile: String,
    /// The absolute config object the active profile was loaded from.
    pub(crate) config_object: PathBuf,
    /// Every effective tool-writable root: trusted inputs must lie outside them.
    pub(crate) roots: Vec<PathBuf>,
}

/// Digest of the raw configuration entry exactly as the operator wrote it.
fn digest_table(table: &toml::value::Table) -> String {
    fn canonical(value: &toml::Value) -> serde_json::Value {
        match value {
            toml::Value::String(s) => serde_json::Value::String(s.clone()),
            toml::Value::Integer(i) => serde_json::Value::from(*i),
            toml::Value::Float(f) => serde_json::Value::from(f.to_string()),
            toml::Value::Boolean(b) => serde_json::Value::Bool(*b),
            toml::Value::Datetime(d) => serde_json::Value::String(d.to_string()),
            toml::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(canonical).collect())
            }
            toml::Value::Table(table) => serde_json::Value::Object(
                table
                    .iter()
                    .map(|(key, value)| (key.clone(), canonical(value)))
                    .collect(),
            ),
        }
    }
    let rendered = canonical(&toml::Value::Table(table.clone())).to_string();
    sha256_hex(&[b"rustain-mcp-oauth-entry-v1", rendered.as_bytes()])
}

/// The digest an operator writes into `entry_digest` for `[tools.config.mcp.<id>]`.
pub(crate) fn entry_digest_for(config_text: &str, id: &str) -> Result<String, Refusal> {
    let value: toml::Value = toml::from_str(config_text).map_err(|_| Refusal::Authority)?;
    let table = value
        .get("tools")
        .and_then(|v| v.get("config"))
        .and_then(|v| v.get("mcp"))
        .and_then(|v| v.get(id))
        .and_then(toml::Value::as_table)
        .ok_or(Refusal::Authority)?;
    Ok(digest_table(table))
}

/// The approved destination and identity an attachment is allowed to use.
#[derive(Clone, Debug)]
pub(crate) struct Verified {
    pub(crate) approval: Approval,
    /// The protected authority revision at verification time.
    pub(crate) revision: String,
    pub(crate) roots: Vec<PathBuf>,
    /// The anchor bytes the revision was computed over.
    pub(crate) anchor_pem: Vec<u8>,
}

impl Verified {
    pub(crate) fn anchor(&self) -> Result<Vec<reqwest13::Certificate>, Refusal> {
        super::net::parse_anchor(&self.anchor_pem)
    }
}

/// Prove that the effective definition of `spec` is the one the operator
/// approved: a profile entry of this id, from the approved profile, defined in
/// the approved absolute config object (whose trusted ancestry is checked and
/// whose raw entry digests to the approved value), with the exact approved
/// resource URL. Anything else is an unproved authority; nothing is attached.
pub(crate) fn verify(
    approvals: &Approvals,
    spec: &McpServerSpec,
    url: &str,
    effective: &Effective,
) -> Result<Option<Verified>, Refusal> {
    let Some(approval) = approvals.by_id(&spec.id) else {
        // No approval for this id. A different id claiming an approved
        // destination is a collision, not a pass-through.
        return if approvals.by_resource(url).is_some() {
            Err(Refusal::Collision)
        } else {
            Ok(None)
        };
    };
    // Network authority first: the destination must be numeric loopback HTTPS.
    let resource = LoopbackHttps::parse(url).map_err(|_| Refusal::Authority)?;
    if resource != approval.resource {
        return Err(Refusal::Authority);
    }
    let McpServerSource::Profile { profile_name } = &spec.source else {
        return Err(Refusal::Collision);
    };
    if spec.transport != McpTransport::Http
        || *profile_name != approval.profile
        || effective.profile != approval.profile
        || effective.config_object != approval.config_object
    {
        return Err(Refusal::Authority);
    }
    fsx::outside_roots(&approval.config_object, &effective.roots)
        .map_err(|_| Refusal::Authority)?;
    let bytes = fsx::read_trusted_file(&approval.config_object, MAX_CONFIG_BYTES)
        .map_err(|_| Refusal::Authority)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| Refusal::Authority)?;
    if entry_digest_for(text, &spec.id)? != approval.entry_digest {
        return Err(Refusal::Authority);
    }
    // The entry's raw URL must be the approved literal: no expansion produced it.
    let value: toml::Value = toml::from_str(text).map_err(|_| Refusal::Authority)?;
    let raw_url = value
        .get("tools")
        .and_then(|v| v.get("config"))
        .and_then(|v| v.get("mcp"))
        .and_then(|v| v.get(&spec.id))
        .and_then(|v| v.get("url"))
        .and_then(toml::Value::as_str);
    if raw_url != Some(approval.resource.as_str()) {
        return Err(Refusal::Authority);
    }
    let anchor_pem = approval.anchor_bytes(&effective.roots)?;
    Ok(Some(Verified {
        revision: approval.revision(&anchor_pem),
        approval: approval.clone(),
        roots: effective.roots.clone(),
        anchor_pem,
    }))
}

#[cfg(test)]
impl Approval {
    /// A syntactically valid approval for unit tests (never touches the disk).
    pub(crate) fn for_tests(iss_mode: IssMode) -> Self {
        let parse = |value: &str| LoopbackHttps::parse(value).expect("fixture url");
        Self {
            id: "protected".into(),
            profile: "coding".into(),
            config_object: PathBuf::from("/nonexistent/coding.toml"),
            entry_digest: "0".repeat(64),
            resource: parse("https://127.0.0.1:9001/mcp"),
            prm_url: parse("https://127.0.0.1:9001/.well-known/oauth-protected-resource/mcp"),
            issuer: parse("https://127.0.0.1:9002/as"),
            issuer_metadata_url: parse(
                "https://127.0.0.1:9002/.well-known/oauth-authorization-server/as",
            ),
            authorization_endpoint: parse("https://127.0.0.1:9002/as/authorize"),
            token_endpoint: parse("https://127.0.0.1:9002/as/token"),
            client_id: "rustain-public".into(),
            scopes: vec!["mcp.read".into()],
            redirect_path: "/callback/unit".into(),
            iss_mode,
            trust_anchor: PathBuf::from("/nonexistent/ca.pem"),
            handoff: None,
            refresh: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const PROFILE: &str = r#"
[tools.config.mcp.protected]
transport = "http"
url = "https://127.0.0.1:8443/mcp"
"#;

    #[test]
    fn the_entry_digest_covers_every_key_of_the_entry() {
        let a = entry_digest_for(PROFILE, "protected").unwrap();
        let swapped = PROFILE.replace("8443", "8444");
        assert_ne!(a, entry_digest_for(&swapped, "protected").unwrap());
        let extra = format!("{PROFILE}persistent = true\n");
        assert_ne!(a, entry_digest_for(&extra, "protected").unwrap());
        assert!(entry_digest_for(PROFILE, "other").is_err());
    }
}
