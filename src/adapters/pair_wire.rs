//! The pairing rendezvous wire (Story 26.2, ADR-26-2-01 §2).
//!
//! Fixed typed fields only: every body is one small JSON object with
//! `deny_unknown_fields`, at most [`MAX_BODY`] bytes, and no field can carry a
//! peer payload, a path, a file or a target to fetch. The same types are used by
//! the registrar, the publisher socket and the endpoint client, so a shape
//! cannot drift between them.
//!
//! The link names its origin and carries 256 random bits of one-time secret. It
//! never goes into a URL, a query string or a header: the secret travels only in
//! the body of the one claim request.

use serde::{Deserialize, Serialize};

use crate::domain::services::pairing::{
    CeremonyId, Deadline, Hex, Phase, PublicKey, Role, SignedCommitment, Vote,
};

/// Largest request or reply body, in bytes (ADR §3: 4 KiB messages).
pub const MAX_BODY: usize = 4096;

/// Largest request head (request line plus headers), in bytes.
pub const MAX_HEAD: usize = 4096;

/// The only path prefix the registrar answers.
pub const ROUTE_PREFIX: &str = "/pair/v1/";

/// The link's fixed prefix; the number is the protocol version.
pub const LINK_PREFIX: &str = "rustain-pair-v1.";

/// The routes. Mint, claim, poll, vote, cancel and status, nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// Ask for a one-time nonce to sign.
    MintChallenge,
    /// Mint an invitation (the delegated issuer only).
    Mint,
    /// Present a link: the first valid presentation wins it.
    Claim,
    /// Publish a signed commitment.
    Commit,
    /// Open a contribution.
    Reveal,
    /// Count a signed *yes*.
    Vote,
    /// Read the public state of one ceremony.
    Status,
    /// End an undecided ceremony.
    Cancel,
}

impl Route {
    /// Every route, for tables and tests.
    pub const ALL: [Self; 8] = [
        Self::MintChallenge,
        Self::Mint,
        Self::Claim,
        Self::Commit,
        Self::Reveal,
        Self::Vote,
        Self::Status,
        Self::Cancel,
    ];

    /// The exact request path.
    #[must_use]
    pub fn path(self) -> &'static str {
        match self {
            Self::MintChallenge => "/pair/v1/mint-challenge",
            Self::Mint => "/pair/v1/mint",
            Self::Claim => "/pair/v1/claim",
            Self::Commit => "/pair/v1/commit",
            Self::Reveal => "/pair/v1/reveal",
            Self::Vote => "/pair/v1/vote",
            Self::Status => "/pair/v1/status",
            Self::Cancel => "/pair/v1/cancel",
        }
    }

    /// The route an exact path names, if any. No prefix match, no normalisation.
    #[must_use]
    pub fn from_path(path: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|route| route.path() == path)
    }
}

/// `MintChallenge` reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MintChallengeReply {
    /// Sign [`crate::domain::services::pairing::mint_message`] over this.
    pub nonce: Hex<32>,
}

/// `Mint` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MintRequest {
    /// The issuer asking.
    pub issuer: PublicKey,
    /// The nonce from the challenge.
    pub nonce: Hex<32>,
    /// The issuer's signature over the mint message.
    pub signature: Hex<64>,
}

/// `Mint` reply: the whole link is built from these and the origin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MintReply {
    /// The ceremony.
    pub ceremony: CeremonyId,
    /// The one-time secret.
    pub secret: Hex<32>,
    /// Seconds the invitation lives from now.
    pub expires_in_secs: u64,
}

/// `Claim` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimRequest {
    /// The ceremony the link names.
    pub ceremony: CeremonyId,
    /// The link's secret.
    pub secret: Hex<32>,
    /// The key the presenter will act under.
    pub presenter: PublicKey,
    /// The presenter's proof it holds that key.
    pub signature: Hex<64>,
}

/// `Commit` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitRequest {
    /// The ceremony.
    pub ceremony: CeremonyId,
    /// Whose commitment.
    pub role: Role,
    /// The signed commitment.
    pub commitment: SignedCommitment,
}

/// `Reveal` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevealRequest {
    /// The ceremony.
    pub ceremony: CeremonyId,
    /// Whose contribution.
    pub role: Role,
    /// The opening.
    pub contribution: Hex<32>,
}

/// `Vote` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoteRequest {
    /// The ceremony.
    pub ceremony: CeremonyId,
    /// The role voting.
    pub role: Role,
    /// The signed *yes*.
    pub vote: Vote,
}

/// `Status` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusRequest {
    /// The ceremony.
    pub ceremony: CeremonyId,
    /// Also say how long the invitation has left (display only). Absent for a
    /// client that does not ask, which then gets exactly the reply it always got:
    /// an older client's strict reader never sees the extra field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expiry: bool,
}

/// `Cancel` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelRequest {
    /// The ceremony.
    pub ceremony: CeremonyId,
    /// Who ends it.
    pub role: Role,
    /// That role's signature over the cancel message.
    pub signature: Hex<64>,
}

/// Where publication of a decided ceremony stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Publication {
    /// No decision yet.
    NotDecided,
    /// Decided; the roster is not yet replaced.
    Pending,
    /// The roster replacement and its directory sync completed.
    Published,
    /// The publisher refused to publish; nothing was granted.
    Refused,
}

/// `Status` reply: the public state both endpoints verify and derive their
/// words from. Nothing secret: the link secret never appears.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusReply {
    /// Where the ceremony stands.
    pub phase: Phase,
    /// The origin the link named.
    pub origin: String,
    /// The issuer.
    pub issuer: PublicKey,
    /// The presenter, once the link is claimed.
    pub presenter: Option<PublicKey>,
    /// The registrar's deadline.
    pub deadline: Deadline,
    /// Published commitments, issuer then presenter.
    pub commitments: [Option<SignedCommitment>; 2],
    /// Verified openings, issuer then presenter.
    pub openings: [Option<Hex<32>>; 2],
    /// The transcript, once both openings are verified.
    pub transcript: Option<Hex<32>>,
    /// Which roles have a counted vote. A claim, not a proof: an endpoint decides
    /// from [`Self::votes`], which it verifies itself.
    pub voted: [bool; 2],
    /// The counted votes themselves (issuer then presenter), signed over the
    /// transcript, so an endpoint verifies both approvals with the participants'
    /// own keys instead of believing a boolean.
    #[serde(default, skip_serializing_if = "no_votes")]
    pub votes: [Option<Vote>; 2],
    /// Where publication stands.
    pub publication: Publication,
    /// Seconds the invitation still lives on the registrar's clock, for the
    /// countdown the screens paint. Display only: expiry is enforced by the
    /// registrar, never by this number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_secs: Option<u64>,
}

fn no_votes(votes: &[Option<Vote>; 2]) -> bool {
    votes.iter().all(Option::is_none)
}

/// Why the registrar refused. A closed set: the client maps each to its own
/// words and the registrar never sends free text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Not a well-formed request for a known route.
    BadRequest,
    /// A signature or proof does not verify.
    BadProof,
    /// The ceremony is unknown (or was dropped).
    Unknown,
    /// Past the deadline.
    Expired,
    /// The link was already used.
    AlreadyUsed,
    /// The link's secret is wrong.
    BadLink,
    /// This event does not belong to the ceremony's phase.
    WrongPhase,
    /// The ceremony ended with no trust.
    Ended,
    /// The decision needs both votes.
    Unconfirmed,
    /// The issuer is not delegated on this registrar.
    NotDelegated,
    /// Six invitations in the rolling window, or the quiet window after a restart.
    RateLimited,
    /// A ceremony is already live for the issuer.
    Busy,
    /// The registrar is at capacity.
    Capacity,
    /// A refusal that must not distinguish its reason.
    Refused,
    /// The registrar or its publisher cannot serve right now.
    Unavailable,
}

/// The body of every non-success reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorReply {
    /// The reason class.
    pub error: ErrorCode,
    /// For [`ErrorCode::RateLimited`]: seconds until a retry can succeed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
}

// ─── the link ───────────────────────────────────────────────────────────────

/// Why a pasted string is not a usable pair link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// Not a pair link at all.
    NotALink,
    /// A pair link of another protocol version.
    Version,
    /// A pair link whose fields are damaged or out of bounds.
    Invalid,
}

/// Everything a link carries.
#[derive(Clone, PartialEq, Eq)]
pub struct PairLink {
    /// The registrar's origin: `https://host[:port]`.
    pub origin: String,
    /// The issuing server's key.
    pub issuer: PublicKey,
    /// The ceremony.
    pub ceremony: CeremonyId,
    /// The one-time secret. Never logged.
    pub secret: Hex<32>,
}

impl std::fmt::Debug for PairLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairLink")
            .field("origin", &self.origin)
            .field("issuer", &self.issuer)
            .field("ceremony", &self.ceremony)
            .field("secret", &"********")
            .finish()
    }
}

/// The canonical origin text for `origin`: `https`, a host, an optional non-zero
/// port, and nothing else (no user info, path, query or fragment).
#[must_use]
pub fn canonical_origin(origin: &str) -> Option<String> {
    let url = url::Url::parse(origin).ok()?;
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
        || url.port() == Some(0)
    {
        return None;
    }
    let canonical = url.origin().ascii_serialization();
    (canonical.len() <= 255).then_some(canonical)
}

impl PairLink {
    /// The link text. Fields are hex and base64url: no separator can appear in a
    /// field, so there is exactly one parse.
    #[must_use]
    pub fn encode(&self) -> String {
        use base64::Engine as _;
        format!(
            "{LINK_PREFIX}{}.{}.{}.{}",
            hex::encode(self.issuer.0),
            hex::encode(self.ceremony.0),
            hex::encode(self.secret.0),
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(self.origin.as_bytes()),
        )
    }

    /// Parse a pasted link, refusing every damaged, oversized or foreign one.
    pub fn parse(text: &str) -> Result<Self, LinkError> {
        use base64::Engine as _;
        let text = text.trim();
        if text.len() > 512 {
            return Err(LinkError::Invalid);
        }
        let Some(rest) = text.strip_prefix("rustain-pair-") else {
            return Err(LinkError::NotALink);
        };
        let Some(rest) = rest.strip_prefix("v1.") else {
            return if rest.starts_with('v') && rest.contains('.') {
                Err(LinkError::Version)
            } else {
                Err(LinkError::NotALink)
            };
        };
        let parts: Vec<&str> = rest.split('.').collect();
        let [issuer, ceremony, secret, origin] = parts.as_slice() else {
            return Err(LinkError::Invalid);
        };
        let fixed = |text: &str| -> Result<Vec<u8>, LinkError> {
            hex::decode(text).map_err(|_| LinkError::Invalid)
        };
        let origin = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(origin)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|text| canonical_origin(&text).filter(|canonical| *canonical == text))
            .ok_or(LinkError::Invalid)?;
        Ok(Self {
            origin,
            issuer: Hex(fixed(issuer)?.try_into().map_err(|_| LinkError::Invalid)?),
            ceremony: Hex(fixed(ceremony)?
                .try_into()
                .map_err(|_| LinkError::Invalid)?),
            secret: Hex(fixed(secret)?.try_into().map_err(|_| LinkError::Invalid)?),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link() -> PairLink {
        PairLink {
            origin: "https://relay.example:8443".to_owned(),
            issuer: Hex([1; 32]),
            ceremony: Hex([2; 16]),
            secret: Hex([3; 32]),
        }
    }

    #[test]
    fn a_link_round_trips_and_names_nothing_secret_in_debug() {
        let text = link().encode();
        assert_eq!(PairLink::parse(&text), Ok(link()));
        assert!(!format!("{:?}", link()).contains(&hex::encode([3; 32])));
        // Surrounding whitespace from a paste is not part of the link.
        assert_eq!(PairLink::parse(&format!("  {text}\n")), Ok(link()));
    }

    #[test]
    fn damaged_foreign_and_future_links_are_told_apart() {
        let text = link().encode();
        assert_eq!(PairLink::parse("hello"), Err(LinkError::NotALink));
        assert_eq!(
            PairLink::parse(&text.replace("v1.", "v2.")),
            Err(LinkError::Version)
        );
        assert_eq!(
            PairLink::parse(&text.replacen(&hex::encode([1_u8; 32]), &hex::encode([1_u8; 31]), 1)),
            Err(LinkError::Invalid)
        );
        assert_eq!(
            PairLink::parse(&format!("{text}{}", "a".repeat(600))),
            Err(LinkError::Invalid)
        );
    }

    #[test]
    fn only_a_bare_https_origin_is_an_origin() {
        for bad in [
            "http://relay.example",
            "https://user:pw@relay.example",
            "https://relay.example/path",
            "https://relay.example/?q=1",
            "https://relay.example/#f",
            "https://relay.example:0",
            "relay.example",
        ] {
            assert_eq!(canonical_origin(bad), None, "{bad}");
        }
        assert_eq!(
            canonical_origin("https://127.0.0.1:8443/").as_deref(),
            Some("https://127.0.0.1:8443")
        );
        // A non-canonical spelling cannot ride inside a link.
        let mut crooked = link();
        crooked.origin = "https://Relay.Example:8443".to_owned();
        assert_eq!(PairLink::parse(&crooked.encode()), Err(LinkError::Invalid));
    }

    /// Task 0b: the sanitized bytes captured from the real `relay pair-local`
    /// binary, driven by an independent client (`tests/fixtures/pair-26-2/`), go
    /// through the production decoder and re-encode to the same JSON. A shape that
    /// drifts from what the running registrar speaks fails here.
    #[test]
    fn captured_rendezvous_exchanges_decode_and_re_encode_unchanged() {
        fn round<T: serde::Serialize + serde::de::DeserializeOwned>(value: &serde_json::Value) {
            let typed: T = serde_json::from_value(value.clone()).expect("decodes");
            assert_eq!(&serde_json::to_value(&typed).expect("encodes"), value);
        }
        let text = include_str!("../../tests/fixtures/pair-26-2/rendezvous.jsonl");
        let mut seen = std::collections::BTreeSet::new();
        for line in text.lines() {
            let exchange: serde_json::Value = serde_json::from_str(line).expect("line");
            let route = exchange["route"].as_str().expect("route");
            let status = exchange["status"].as_u64().expect("status");
            let (request, response) = (&exchange["request"], &exchange["response"]);
            assert!(
                Route::from_path(&format!("/pair/v1/{route}")).is_some(),
                "{route}"
            );
            match route {
                "mint-challenge" => assert_eq!(request, &serde_json::json!({})),
                "mint" => round::<MintRequest>(request),
                "claim" => round::<ClaimRequest>(request),
                "commit" => round::<CommitRequest>(request),
                "reveal" => round::<RevealRequest>(request),
                "vote" => round::<VoteRequest>(request),
                "status" => round::<StatusRequest>(request),
                "cancel" => round::<CancelRequest>(request),
                other => panic!("unexpected route {other}"),
            }
            if status == 200 {
                match route {
                    "mint-challenge" => round::<MintChallengeReply>(response),
                    "mint" => round::<MintReply>(response),
                    "status" => round::<StatusReply>(response),
                    _ => assert_eq!(response, &serde_json::json!({})),
                }
            } else {
                round::<ErrorReply>(response);
            }
            seen.insert((route.to_owned(), status));
        }
        for expected in [
            ("mint", 200),
            ("mint", 403),
            ("claim", 200),
            ("claim", 409),
            ("claim", 403),
            ("vote", 403),
            ("cancel", 403),
            ("status", 404),
        ] {
            assert!(
                seen.contains(&(expected.0.to_owned(), expected.1)),
                "the capture lacks {expected:?}"
            );
        }
    }

    #[test]
    fn routes_match_exact_paths_only() {
        for route in Route::ALL {
            assert_eq!(Route::from_path(route.path()), Some(route));
        }
        for bad in [
            "/pair/v1/",
            "/pair/v1/mint/",
            "/pair/v1/mint?x=1",
            "/pair/v1/../v1/mint",
            "/Pair/v1/mint",
            "/pair/v2/mint",
        ] {
            assert_eq!(Route::from_path(bad), None, "{bad}");
        }
    }

    #[test]
    fn unknown_fields_and_wrong_widths_are_refused() {
        assert!(
            serde_json::from_str::<StatusRequest>(
                r#"{"ceremony":"00112233445566778899aabbccddeeff"}"#
            )
            .is_ok()
        );
        assert!(
            serde_json::from_str::<StatusRequest>(
                r#"{"ceremony":"00112233445566778899aabbccddeeff","path":"/etc/passwd"}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<StatusRequest>(r#"{"ceremony":"00ff"}"#).is_err());
    }
}
