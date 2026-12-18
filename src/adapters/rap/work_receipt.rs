//! Signed work receipts (Story 24.4, ADR-24-4-01): exporting an ended task record under the
//! node's existing identity, and verifying a receipt offline.
//!
//! The byte contract is [`crate::domain::models::work_receipt`]; this module adds the node key
//! (sign) and the RAP identity binding plus strict Ed25519 verification (check). Trust is never
//! taken from the file: only an independently supplied [`PeerId`] can make a verdict `verified`.

use crate::domain::models::PeerId;
use crate::domain::models::work_receipt::{self as receipt, Analysis, Facts, Reject};

use super::{AgentSigner, verify_work_receipt};

/// The outcome of checking a file. Everything except [`Verdict::Verified`] is a refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// A valid signature by the pinned peer over a fully checked chain.
    Verified,
    /// A valid v1 record with no seal; `open` while its task has no `end`.
    Unsigned { open: bool },
    /// A valid signature, but no independent pin was given: the file's own key proves nothing.
    UntrustedSigner,
    /// A valid signature by a peer other than the pinned one.
    PeerMismatch,
    /// The seal is well formed but the signature does not verify over the transcript.
    BadSignature,
    /// The file is not a valid record or receipt.
    Invalid(Reject),
}

impl Verdict {
    pub fn word(&self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Unsigned { .. } => "unsigned",
            Self::UntrustedSigner => "untrusted_signer",
            Self::PeerMismatch => "peer_mismatch",
            Self::BadSignature => "bad_signature",
            Self::Invalid(reject) => reject.word(),
        }
    }

    /// Only a pinned success exits 0.
    pub fn exit_code(&self) -> i32 {
        i32::from(!matches!(self, Self::Verified))
    }
}

/// A verdict with the facts it is about, kept apart: the signer (trust), the task (identity)
/// and what the task recorded (outcome, completeness, gaps). A signature never changes the last.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub verdict: Verdict,
    /// The peer whose key signed the seal (the candidate, unless the verdict is `verified`).
    pub signer: Option<PeerId>,
    pub facts: Option<Facts>,
}

/// Check `bytes` (a whole file, already bounded by the reader) against an optional pin.
///
/// Integrity first and always: the chain, the canonical seal and the signature are validated
/// before the pin is looked at, so a missing pin turns a good signature into `untrusted_signer`
/// and nothing else. A file without a seal is `unsigned` whatever the pin says.
pub fn verify_receipt(bytes: &[u8], pin: Option<&PeerId>) -> Report {
    let analysis = match receipt::analyze(bytes) {
        Ok(analysis) => analysis,
        Err(reject) => {
            return Report {
                verdict: Verdict::Invalid(reject),
                signer: None,
                facts: None,
            };
        }
    };
    let (facts, signer, signature, unsigned_seal) = match analysis {
        Analysis::Unsigned { facts } => {
            return Report {
                verdict: Verdict::Unsigned {
                    open: facts.is_none(),
                },
                signer: None,
                facts,
            };
        }
        Analysis::Sealed {
            facts,
            signer,
            signature,
            unsigned_seal,
        } => (facts, signer, signature, unsigned_seal),
    };
    let Ok(peer) = verify_work_receipt(&signer, &unsigned_seal, &signature) else {
        return Report {
            verdict: Verdict::BadSignature,
            signer: PeerId::from_public_key(&signer).ok(),
            facts: Some(facts),
        };
    };
    let verdict = match pin {
        None => Verdict::UntrustedSigner,
        Some(pin) if *pin == peer => Verdict::Verified,
        Some(_) => Verdict::PeerMismatch,
    };
    Report {
        verdict,
        signer: Some(peer),
        facts: Some(facts),
    }
}

/// The receipt for `snapshot`: its exact bytes, then one seal signed by `signer`. The snapshot
/// must be an ended, unsealed, valid record of `file_task`.
pub fn export_receipt(
    signer: &AgentSigner,
    snapshot: &[u8],
    file_task: &str,
) -> Result<Vec<u8>, Reject> {
    let exportable = receipt::prepare_export(snapshot, file_task)?;
    let public_key: [u8; 32] = signer
        .identity()
        .public_key
        .as_slice()
        .try_into()
        .expect("a node identity is an Ed25519 key");
    let fields = exportable.seal_fields(&public_key);
    let signature = signer.sign_work_receipt(&fields.canonical(None));
    let mut out = Vec::with_capacity(snapshot.len() + 512);
    out.extend_from_slice(snapshot);
    out.extend_from_slice(&fields.canonical(Some(&hex::encode(signature.as_bytes()))));
    out.push(b'\n');
    Ok(out)
}
