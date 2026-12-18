//! `session work-record export` and `verify` (Story 24.4, ADR-24-4-01).
//!
//! `export` signs one ended, settled task record under the node's existing identity key and
//! publishes it as a new private file. `verify` checks such a file offline: it reads one named
//! regular file with a hard byte bound and needs no store, key, network or configuration. Every
//! diagnostic is fixed text, never an echo of the file or a path.

use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::adapters::filesystem::{
    FileSystemStorage, PublishError, SnapshotError, publish_new_private_file,
};
use crate::adapters::rap::IdentityKeyStore;
use crate::adapters::rap::work_receipt::{Report, Verdict, export_receipt, verify_receipt};
use crate::domain::models::PeerId;
use crate::domain::models::work_receipt::{self as receipt, Facts};

const SCHEMA_VERSION: u32 = 1;

/// Why the named input could not even be read as a candidate.
enum Input {
    Bytes(Vec<u8>),
    Unreadable,
    NotRegular,
}

/// At most [`receipt::RECEIPT_MAX_BYTES`] + 1 bytes of one regular file. A FIFO or device is
/// refused on the opened descriptor without blocking on it.
fn read_input(path: &Path) -> Input {
    let Ok(mut file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    else {
        return Input::Unreadable;
    };
    match file.metadata() {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Input::NotRegular,
        Err(_) => return Input::Unreadable,
    }
    match read_bounded(&mut file, receipt::RECEIPT_MAX_BYTES as u64) {
        Ok(bytes) => Input::Bytes(bytes),
        Err(_) => Input::Unreadable,
    }
}

/// At most `max + 1` bytes of `reader`: one more than a receipt can hold, so that an oversize
/// input is seen as oversize without being read to its end.
fn read_bounded(reader: &mut impl Read, max: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(max + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An endless source that counts what is taken from it.
    struct Endless(u64);

    impl Read for Endless {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            buf.fill(b'x');
            self.0 += buf.len() as u64;
            Ok(buf.len())
        }
    }

    #[test]
    fn an_oversize_input_is_cut_one_byte_past_the_limit_without_reading_on() {
        let mut source = Endless(0);
        let max = receipt::RECEIPT_MAX_BYTES as u64;
        let bytes = read_bounded(&mut source, max).unwrap();
        assert_eq!(bytes.len() as u64, max + 1);
        // The source is asked for little more than the bound (one buffer's worth at most).
        assert!(source.0 <= max + 1 + 8192, "{} bytes consumed", source.0);
    }
}

fn enum_text<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn gaps_of(facts: &Facts) -> Vec<String> {
    facts.gaps.iter().map(enum_text).collect()
}

/// What a refusal says, in fixed words.
fn reason(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Verified => String::new(),
        Verdict::Unsigned { open: true } => {
            "valid v1 record with no seal, and its task has no end: it proves nothing".into()
        }
        Verdict::Unsigned { open: false } => {
            "valid v1 record with no seal: it proves nothing about who wrote it".into()
        }
        Verdict::UntrustedSigner => {
            "the signature is valid, but no --expect-peer was given: the file's own key is not a trust anchor"
                .into()
        }
        Verdict::PeerMismatch => "the file is signed by a different peer than --expect-peer".into(),
        Verdict::BadSignature => "the seal's signature does not verify".into(),
        Verdict::Invalid(reject) => reject.to_string(),
    }
}

/// The verdict of `file` against an optional pin, written to `out`; the process exit code.
/// Nothing but the named file is read.
pub fn run_verify(
    file: &Path,
    expect_peer: Option<&str>,
    json_output: bool,
    out: &mut dyn Write,
) -> i32 {
    let pin = match expect_peer.map(PeerId::parse) {
        None => None,
        Some(Ok(peer)) => Some(peer),
        Some(Err(_)) => {
            return render_refusal(
                "invalid_pin",
                "--expect-peer is not a PeerId (68 lowercase hex digits starting 1220)",
                json_output,
                out,
            );
        }
    };
    let report = match read_input(file) {
        Input::Bytes(bytes) => verify_receipt(&bytes, pin.as_ref()),
        Input::Unreadable => {
            return render_refusal("unreadable", "the file could not be read", json_output, out);
        }
        Input::NotRegular => {
            return render_refusal(
                "not_a_regular_file",
                "only a regular file can be verified",
                json_output,
                out,
            );
        }
    };
    render(&report, pin.as_ref(), json_output, out)
}

fn render_refusal(word: &str, why: &str, json_output: bool, out: &mut dyn Write) -> i32 {
    let _ = if json_output {
        writeln!(
            out,
            "{}",
            json!({"schema_version": SCHEMA_VERSION, "verdict": word, "exit_code": 1, "reason": why})
        )
    } else {
        writeln!(out, "verdict: {word}\nreason: {why}")
    };
    1
}

fn render(report: &Report, pin: Option<&PeerId>, json_output: bool, out: &mut dyn Write) -> i32 {
    let verdict = &report.verdict;
    let code = verdict.exit_code();
    let signer = report.signer.as_ref().map(PeerId::to_string);
    let result = if json_output {
        let mut doc = json!({
            "schema_version": SCHEMA_VERSION,
            "verdict": verdict.word(),
            "exit_code": code,
            "signer": signer,
            "signer_trusted": *verdict == Verdict::Verified,
            "expected_peer": pin.map(PeerId::to_string),
            "reason": (!matches!(verdict, Verdict::Verified)).then(|| reason(verdict)),
            "open": matches!(verdict, Verdict::Unsigned { open: true }).then_some(true),
        });
        if let (Some(facts), Value::Object(map)) = (&report.facts, &mut doc) {
            map.insert("task".into(), facts.task.as_str().into());
            map.insert("head".into(), facts.head.as_str().into());
            map.insert("outcome".into(), enum_text(&facts.outcome).into());
            map.insert("complete".into(), facts.complete.into());
            map.insert("gaps".into(), json!(gaps_of(facts)));
        }
        writeln!(out, "{doc}")
    } else {
        let mut text = format!("verdict: {}\n", verdict.word());
        if *verdict != Verdict::Verified {
            text += &format!("reason: {}\n", reason(verdict));
        }
        if let Some(peer) = &signer {
            let label = if *verdict == Verdict::Verified {
                "signer (trusted, matches --expect-peer)"
            } else {
                "signer (not trusted)"
            };
            text += &format!("{label}: {peer}\n");
        }
        if let Some(facts) = &report.facts {
            text += &format!(
                "task: {}\nhead: {}\n",
                facts.task.as_str(),
                facts.head.as_str()
            );
            text += &format!(
                "recorded outcome: {}\nrecorded complete: {}\nrecorded gaps: {}\n",
                enum_text(&facts.outcome),
                facts.complete,
                if facts.gaps.is_empty() {
                    "none".to_owned()
                } else {
                    gaps_of(facts).join(", ")
                },
            );
        }
        if *verdict == Verdict::Verified {
            text += "A signature shows which node vouched for these bytes, not that the recorded events are true, complete or current.\n";
        }
        write!(out, "{text}")
    };
    let _ = result;
    code
}

/// Export one ended task of `session` to the new file `output`, signed with the identity key in
/// `data_dir`. `protected` is the whole session-store namespace, which nothing may be written
/// into. Fails, writing nothing, on any refusal; never creates a key or repairs a record.
pub async fn run_export(
    session: &str,
    task: &str,
    output: &Path,
    storage: &FileSystemStorage,
    data_dir: &Path,
    protected: &Path,
    out: &mut dyn Write,
) -> Result<()> {
    let snapshot = match storage.snapshot_settled_work_record(session, task).await {
        Ok(bytes) => bytes,
        Err(SnapshotError::Absent) => bail!("the session has no work record for that task"),
        Err(other) => bail!("{other}"),
    };
    let signer = match IdentityKeyStore::new(data_dir).load_checked() {
        Ok(signer) => signer,
        Err(_) => bail!(
            "the node identity key is missing, malformed or not a private (0600) regular file of this user; no key is created for an export"
        ),
    };
    let bytes = export_receipt(&signer, &snapshot, task).map_err(|e| anyhow::anyhow!("{e}"))?;
    match publish_new_private_file(output, &bytes, protected) {
        Ok(()) => {}
        Err(PublishError::PublishedUnconfirmed) => bail!(
            "the receipt was published as {} but its directory entry could not be made durable; check it with `verify` before relying on it",
            output.display()
        ),
        Err(PublishError::Io(_)) => {
            bail!("the receipt could not be written; nothing was published")
        }
        Err(other) => bail!("{other}"),
    }
    writeln!(
        out,
        "Exported task {task} signed by {}. Give the recipient this PeerId through a trusted channel; verify with `rustain session work-record verify <file> --expect-peer <PeerId>`.",
        signer.identity().peer_id
    )?;
    Ok(())
}
