//! The link a person copies: `rustain://watch/v1.<peer id>.<link id>.<secret>`
//! (ADR-26-4-01 §2). The secret never reaches a log: every type that holds it prints a
//! placeholder.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::domain::models::PeerId;

const SCHEME: &str = "rustain://watch/v1.";
/// The whole link text is far shorter; anything longer is not one.
const MAX_LINK_TEXT_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum LinkError {
    #[error("this is not a watch link")]
    Scheme,
    #[error("this watch link has the wrong shape")]
    Shape,
    #[error("this watch link names no valid host")]
    Origin,
    #[error("this watch link is damaged")]
    Damaged,
}

fn encode_bytes(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn decode_array<const N: usize>(text: &str) -> Option<[u8; N]> {
    let bytes = URL_SAFE_NO_PAD.decode(text).ok()?;
    // The canonical text only: two spellings of one value would make two links.
    (encode_bytes(&bytes) == text).then_some(())?;
    <[u8; N]>::try_from(bytes).ok()
}

/// Which grant a frame is about. Not a secret: it is shown (its first eight characters) in
/// the issuer's list and named by every frame after the claim.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LinkId([u8; 16]);

impl LinkId {
    #[must_use]
    pub fn random() -> Self {
        let mut bytes = [0u8; 16];
        OsRng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    #[must_use]
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub fn as_bytes(&self) -> [u8; 16] {
        self.0
    }

    /// The first eight characters, as the issuer's list shows it.
    #[must_use]
    pub fn display_id(&self) -> String {
        encode_bytes(&self.0).chars().take(8).collect()
    }

    pub fn parse(text: &str) -> Result<Self, LinkError> {
        decode_array(text).map(Self).ok_or(LinkError::Damaged)
    }
}

impl fmt::Display for LinkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&encode_bytes(&self.0))
    }
}

impl fmt::Debug for LinkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LinkId({})", self.display_id())
    }
}

impl Serialize for LinkId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for LinkId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

macro_rules! secret_bytes {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone)]
        pub struct $name([u8; 32]);

        impl $name {
            #[must_use]
            pub fn random() -> Self {
                let mut bytes = [0u8; 32];
                OsRng.fill_bytes(&mut bytes);
                Self(bytes)
            }

            #[must_use]
            pub fn from_bytes(bytes: [u8; 32]) -> Self {
                Self(bytes)
            }

            /// The bytes, for the one place that needs them (a signature or a comparison).
            #[must_use]
            pub fn expose(&self) -> &[u8; 32] {
                &self.0
            }

            /// Equal to `other`, in time that does not depend on where they differ.
            #[must_use]
            pub fn matches(&self, other: &Self) -> bool {
                self.0
                    .iter()
                    .zip(other.0.iter())
                    .fold(0u8, |difference, (a, b)| difference | (a ^ b))
                    == 0
            }
        }

        impl PartialEq for $name {
            fn eq(&self, other: &Self) -> bool {
                self.matches(other)
            }
        }

        impl Eq for $name {}

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "(..)"))
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&encode_bytes(&self.0))
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                decode_array(&text)
                    .map(Self)
                    .ok_or_else(|| serde::de::Error::custom("damaged secret"))
            }
        }
    };
}

secret_bytes!(
    /// The unguessable part of a link. Single use: the first valid claim consumes it.
    LinkSecret
);
secret_bytes!(
    /// What a holder proves with after its claim, instead of the link: made by the holder
    /// before the claim, held in memory for the life of its writer connection.
    HolderProof
);

/// A parsed watch link.
#[derive(Clone, PartialEq, Eq)]
pub struct ShareLink {
    origin: PeerId,
    link: LinkId,
    secret: LinkSecret,
}

impl ShareLink {
    #[must_use]
    pub fn new(origin: PeerId, link: LinkId, secret: LinkSecret) -> Self {
        Self {
            origin,
            link,
            secret,
        }
    }

    /// The host that issued the link: the paired peer the claim is sent to.
    #[must_use]
    pub fn origin(&self) -> &PeerId {
        &self.origin
    }

    #[must_use]
    pub fn link(&self) -> LinkId {
        self.link
    }

    #[must_use]
    pub fn secret(&self) -> &LinkSecret {
        &self.secret
    }

    pub fn parse(text: &str) -> Result<Self, LinkError> {
        if text.len() > MAX_LINK_TEXT_BYTES {
            return Err(LinkError::Shape);
        }
        let rest = text.trim().strip_prefix(SCHEME).ok_or(LinkError::Scheme)?;
        let mut parts = rest.split('.');
        let (Some(origin), Some(link), Some(secret), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(LinkError::Shape);
        };
        let origin = PeerId::parse(origin).map_err(|_| LinkError::Origin)?;
        let link = LinkId::parse(link)?;
        let secret = decode_array(secret)
            .map(LinkSecret)
            .ok_or(LinkError::Damaged)?;
        Ok(Self::new(origin, link, secret))
    }

    /// The text to copy. Holds the secret: show it once, never log it.
    #[must_use]
    pub fn encode(&self) -> String {
        format!(
            "{SCHEME}{}.{}.{}",
            self.origin,
            self.link,
            encode_bytes(self.secret.expose())
        )
    }
}

impl fmt::Debug for ShareLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShareLink")
            .field("origin", &self.origin)
            .field("link", &self.link)
            .field("secret", &"..")
            .finish()
    }
}

/// A link as one string inside an attach frame: parsed only where it is acted on, never
/// printed.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LinkText(String);

impl LinkText {
    #[must_use]
    pub fn new(link: &ShareLink) -> Self {
        Self(link.encode())
    }

    /// Whatever was pasted. Judged by [`ShareLink::parse`] where it is used.
    #[must_use]
    pub fn from_pasted(text: String) -> Self {
        Self(text)
    }

    pub fn parse(&self) -> Result<ShareLink, LinkError> {
        ShareLink::parse(&self.0)
    }

    /// The text itself, for the one place that shows it to the person who minted it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for LinkText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LinkText(..)")
    }
}
