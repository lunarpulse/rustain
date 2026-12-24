//! Discovery client: enumerate the registry, probe each entry, project rows.
//!
//! One bad candidate costs only its own probe slot. A candidate that fails any
//! filesystem, credential or signature check is skipped without touching it and
//! without suppressing a healthy sibling. What can make a listing *incomplete*
//! (as opposed to merely shorter) is reported in [`Listing::incomplete`], so a
//! refused, slow or truncated listing is never mistaken for an empty success.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use ed25519_dalek::{Signature, VerifyingKey};
use rand_core::{OsRng, RngCore};
use serde::Serialize;
use tokio::net::UnixStream;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::fsx::{self, DirPolicy, Refusal};
use super::registry::{self, Record, RootRefusal};
use super::wire::{self, Hello, OP_STATUS, SessionState, StatusReply, VERSION};
use super::{MAX_CONCURRENT_PROBES, MAX_REGISTRATION_BYTES, PROBE_DEADLINE, TOTAL_DEADLINE};

const SOCKET_FILE: &str = "mesh.sock";
const TOKEN_FILE: &str = "token";
const REGISTRATION_FILE: &str = "registration.json";

/// One live session as discovery projects it: nothing but these fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub selector: String,
    pub state: SessionState,
    /// Set by the daemon-side tool for the asking session's own row.
    pub is_self: bool,
}

/// Why a listing may be missing sessions that are alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Incomplete {
    /// More candidate entries existed than one listing inspects.
    Truncated,
    /// A responder closed the connection without answering (for example a daemon
    /// at its handler capacity).
    Refused,
    /// A responder did not answer within its probe deadline.
    TimedOut,
    /// A filesystem step failed operationally (for example descriptor exhaustion),
    /// so the candidate could not be judged.
    Unavailable,
    /// The whole-listing deadline, or a cancellation, ended it early.
    Deadline,
}

impl Incomplete {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Truncated => "truncated",
            Self::Refused => "refused",
            Self::TimedOut => "timed_out",
            Self::Unavailable => "unavailable",
            Self::Deadline => "deadline",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    pub rows: Vec<Row>,
    pub incomplete: Vec<Incomplete>,
}

impl Listing {
    pub fn is_complete(&self) -> bool {
        self.incomplete.is_empty()
    }

    fn note(&mut self, reason: Incomplete) {
        if !self.incomplete.contains(&reason) {
            self.incomplete.push(reason);
            self.incomplete.sort();
        }
    }
}

/// What one probe concluded.
enum Outcome {
    Row(Row),
    /// Stale, malformed, wrong-type, mismatched or impostor: not a session.
    Skipped,
    Incomplete(Incomplete),
}

/// List the live sessions under `base`. `own_selector` marks the caller's own
/// row. A missing registry is an empty, complete listing; an unsafe one is a
/// refusal naming what is wrong in fixed words.
///
/// [`TOTAL_DEADLINE`] covers the whole listing, from opening the registry on. It
/// is checked between steps: one filesystem call that blocks in the kernel is not
/// interrupted.
pub async fn list(
    base: &Path,
    own_selector: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Listing, RootRefusal> {
    let deadline = Instant::now() + TOTAL_DEADLINE;
    list_until(base, own_selector, cancel, deadline, fsx::overflow_uid()).await
}

/// [`list`] with the deadline and the overflow UID given.
pub async fn list_until(
    base: &Path,
    own_selector: Option<&str>,
    cancel: &CancellationToken,
    deadline: Instant,
    overflow_uid: u32,
) -> Result<Listing, RootRefusal> {
    let mut listing = Listing::default();
    let out_of_time = || Instant::now() >= deadline;
    let opened = registry::open_root(base, false, overflow_uid)?;
    if out_of_time() {
        listing.note(Incomplete::Deadline);
        return Ok(listing);
    }
    let Some(root) = opened else {
        return Ok(listing);
    };
    let (names, truncated) = registry::candidate_names(&root, out_of_time)?;
    if truncated {
        listing.note(Incomplete::Truncated);
    }
    if out_of_time() {
        listing.note(Incomplete::Deadline);
        return Ok(listing);
    }

    let root = Arc::new(root);
    let mut pending = names.into_iter();
    let mut probes: JoinSet<Outcome> = JoinSet::new();
    while pending.len() > 0 || !probes.is_empty() {
        if out_of_time() {
            listing.note(Incomplete::Deadline);
            break;
        }
        while probes.len() < MAX_CONCURRENT_PROBES {
            let Some(name) = pending.next() else { break };
            let root = root.clone();
            probes.spawn(async move {
                match tokio::time::timeout(PROBE_DEADLINE, probe(&root, &name)).await {
                    Ok(outcome) => outcome,
                    Err(_) => Outcome::Incomplete(Incomplete::TimedOut),
                }
            });
        }
        tokio::select! {
            joined = probes.join_next() => match joined {
                Some(Ok(Outcome::Row(mut row))) => {
                    row.is_self = own_selector == Some(row.selector.as_str());
                    listing.rows.push(row);
                }
                Some(Ok(Outcome::Skipped)) | None => {}
                Some(Ok(Outcome::Incomplete(reason))) => listing.note(reason),
                Some(Err(_)) => listing.note(Incomplete::Refused),
            },
            () = tokio::time::sleep_until(deadline) => {
                listing.note(Incomplete::Deadline);
                break;
            }
            () = cancel.cancelled() => {
                listing.note(Incomplete::Deadline);
                break;
            }
        }
    }
    // Dropping the set aborts probes still in flight.
    drop(probes);
    listing.rows.sort_by(|a, b| a.selector.cmp(&b.selector));
    Ok(listing)
}

/// The registration a probe pinned from the opened directory.
struct Pinned {
    selector: String,
    key: VerifyingKey,
    pid: u32,
}

/// A failed filesystem step: operational errors make the listing incomplete,
/// everything else (missing, invalid, unsafe, wrong type) skips the candidate.
fn judge(refusal: Refusal) -> Outcome {
    if refusal == fsx::IO {
        Outcome::Incomplete(Incomplete::Unavailable)
    } else {
        Outcome::Skipped
    }
}

/// Open and verify one candidate: its directory, registration, token and socket.
fn open_candidate(root: &File, name: &str) -> Result<(File, Pinned), Outcome> {
    let dir = fsx::open_dir(&fsx::through(root, name)).map_err(judge)?;
    fsx::check_dir(&dir, DirPolicy::Private).map_err(judge)?;
    let pinned = read_registration(&dir, name).map_err(judge)?;
    // The token must be a private regular file even though listing never reads it.
    let token = fsx::open_regular(&fsx::through(&dir, TOKEN_FILE)).map_err(judge)?;
    fsx::check_private_file(&token, MAX_REGISTRATION_BYTES).map_err(judge)?;
    fsx::check_socket(&fsx::through(&dir, SOCKET_FILE)).map_err(judge)?;
    Ok((dir, pinned))
}

async fn probe(root: &File, name: &str) -> Outcome {
    let (dir, pinned) = match open_candidate(root, name) {
        Ok(candidate) => candidate,
        Err(outcome) => return outcome,
    };
    let socket = fsx::through(&dir, SOCKET_FILE);
    // A dead daemon leaves a socket nobody listens on: missing or refused is stale.
    // Anything else (a full backlog, descriptor exhaustion) says nothing about the
    // daemon, so the listing cannot claim to be complete.
    let mut stream = match UnixStream::connect(&socket).await {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Outcome::Skipped;
        }
        Err(_) => return Outcome::Incomplete(Incomplete::Refused),
    };
    // The server must be this UID and the very process the registration pinned.
    match stream.peer_cred() {
        Ok(credentials)
            if credentials.uid() == fsx::euid()
                && credentials.pid() == i32::try_from(pinned.pid).ok() => {}
        _ => return Outcome::Skipped,
    }

    let mut nonce = [0u8; 32];
    OsRng.fill_bytes(&mut nonce);
    let hello = Hello {
        v: VERSION,
        op: OP_STATUS.to_owned(),
        nonce: hex::encode(nonce),
    };
    let Ok(hello) = serde_json::to_vec(&hello) else {
        return Outcome::Skipped;
    };
    if wire::write_frame(&mut stream, &hello).await.is_err() {
        return Outcome::Incomplete(Incomplete::Refused);
    }
    let body = match wire::read_frame(&mut stream).await {
        Ok(body) => body,
        // Closed without a reply: refused at capacity or by credentials. A close
        // with our request still unread surfaces as a reset on a Unix socket.
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
            ) =>
        {
            return Outcome::Incomplete(Incomplete::Refused);
        }
        Err(_) => return Outcome::Skipped,
    };
    let Ok(reply) = serde_json::from_slice::<StatusReply>(&body) else {
        return Outcome::Skipped;
    };
    // Unknown or incompatible responders can never masquerade as idle.
    if reply.v != VERSION || reply.selector != pinned.selector {
        return Outcome::Skipped;
    }
    let Some(state) = SessionState::parse(&reply.state) else {
        return Outcome::Skipped;
    };
    let Some(signature) = wire::decode_hex::<64>(&reply.sig) else {
        return Outcome::Skipped;
    };
    let message = wire::challenge(&nonce, &pinned.selector, state);
    if pinned
        .key
        .verify_strict(&message, &Signature::from_bytes(&signature))
        .is_err()
    {
        return Outcome::Skipped;
    }
    Outcome::Row(Row {
        selector: pinned.selector,
        state,
        is_self: false,
    })
}

/// Read and validate `registration.json` from the opened incarnation directory.
fn read_registration(dir: &File, name: &str) -> Result<Pinned, Refusal> {
    let file = fsx::open_regular(&fsx::through(dir, REGISTRATION_FILE))?;
    fsx::check_private_file(&file, MAX_REGISTRATION_BYTES)?;
    let mut body = Vec::new();
    file.take(MAX_REGISTRATION_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|_| fsx::IO)?;
    if body.len() as u64 > MAX_REGISTRATION_BYTES {
        return Err(Refusal("a file larger than the allowed size"));
    }
    let record: Record =
        serde_json::from_slice(&body).map_err(|_| Refusal("an unreadable registration"))?;
    if record.v != VERSION
        || record.pid == 0
        || name != format!("s-{}", record.selector)
        || wire::decode_hex::<16>(&record.selector).is_none()
    {
        return Err(Refusal("an unrecognized registration"));
    }
    let key = wire::decode_hex::<32>(&record.public_key)
        .and_then(|bytes| VerifyingKey::from_bytes(&bytes).ok())
        .ok_or(Refusal("an unrecognized registration"))?;
    Ok(Pinned {
        selector: record.selector,
        key,
        pid: record.pid,
    })
}

#[derive(Serialize)]
struct JsonRow<'a> {
    selector: &'a str,
    state: &'static str,
    #[serde(rename = "self", skip_serializing_if = "std::ops::Not::not")]
    is_self: bool,
}

#[derive(Serialize)]
struct JsonListing<'a> {
    sessions: Vec<JsonRow<'a>>,
    complete: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    incomplete: Vec<&'static str>,
}

/// The one projection shared by `--json` and the `list_sessions` tool.
pub fn render_json(listing: &Listing) -> String {
    let projection = JsonListing {
        sessions: listing
            .rows
            .iter()
            .map(|row| JsonRow {
                selector: &row.selector,
                state: row.state.as_str(),
                is_self: row.is_self,
            })
            .collect(),
        complete: listing.is_complete(),
        incomplete: listing.incomplete.iter().map(|r| r.as_str()).collect(),
    };
    serde_json::to_string(&projection).unwrap_or_else(|_| "{}".to_owned())
}

/// Human text: one `selector  state` line per session.
pub fn render_text(listing: &Listing) -> String {
    let mut text = String::new();
    for row in &listing.rows {
        text.push_str(&row.selector);
        text.push_str("  ");
        text.push_str(row.state.as_str());
        if row.is_self {
            text.push_str("  (this session)");
        }
        text.push('\n');
    }
    if listing.rows.is_empty() && listing.is_complete() {
        text.push_str("No live sessions.\n");
    }
    text
}

/// The sentence that accompanies an incomplete listing.
pub fn incomplete_notice(listing: &Listing) -> Option<String> {
    if listing.is_complete() {
        return None;
    }
    let reasons: Vec<&str> = listing.incomplete.iter().map(|r| r.as_str()).collect();
    Some(format!(
        "Incomplete listing ({}): some live sessions may be missing.",
        reasons.join(", ")
    ))
}

#[cfg(test)]
mod judge_tests {
    use super::*;

    #[test]
    fn operational_errors_make_a_listing_incomplete_and_invalid_entries_skip() {
        for errno in [libc::EMFILE, libc::ENFILE, libc::ENOMEM, libc::EIO] {
            let refusal = Refusal::from(std::io::Error::from_raw_os_error(errno));
            assert!(
                matches!(judge(refusal), Outcome::Incomplete(Incomplete::Unavailable)),
                "errno {errno}"
            );
        }
        for errno in [libc::ENOENT, libc::ELOOP, libc::ENOTDIR, libc::EACCES] {
            let refusal = Refusal::from(std::io::Error::from_raw_os_error(errno));
            assert!(matches!(judge(refusal), Outcome::Skipped), "errno {errno}");
        }
    }
}
