//! Tests of the body files and the fetch state (Story 28.3, I6): what is served, what is kept,
//! what is refused without a file being written, and what every failure leaves on disk.
//! Membership and the posted-hash rule read the projection and are witnessed with real rooms
//! in `tests/p2p/room_boundary.rs`.

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, SystemTime};

use ed25519_dalek::SigningKey;
use parking_lot::Mutex;

use super::*;
use crate::adapters::rap::AgentSigner;

const PRODUCER: u8 = 1;
const OTHER: u8 = 2;

fn peer(seed: u8) -> PeerId {
    AgentSigner::from_signing_key(SigningKey::from_bytes(&[seed; 32]))
        .identity()
        .peer_id
        .clone()
}

/// A room directory of a data directory, private as the store makes them.
struct Env {
    _data: tempfile::TempDir,
    room: RoomId,
    store: BodyStore,
}

impl Env {
    fn new() -> Self {
        let data = tempfile::tempdir().expect("temp dir");
        let room = RoomId::from_hash(Hash32::of(b"room"));
        let rooms = data.path().join(ROOMS_DIR);
        create_private_dir(&rooms).expect("rooms dir");
        create_private_dir(&rooms.join(room.to_hex())).expect("room dir");
        Self {
            store: BodyStore::of(data.path(), &room),
            _data: data,
            room,
        }
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.store.dir())
            .map(|dir| {
                dir.flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }
}

fn body(len: usize) -> Vec<u8> {
    (0..len).map(|at| (at % 251) as u8).collect()
}

fn chunks_of(bytes: &[u8]) -> Vec<(u32, bool, Vec<u8>)> {
    if bytes.is_empty() {
        return vec![(0, true, Vec::new())];
    }
    let parts: Vec<&[u8]> = bytes.chunks(MAX_CHUNK_BYTES).collect();
    let count = parts.len();
    parts
        .into_iter()
        .enumerate()
        .map(|(at, part)| (at as u32, at + 1 == count, part.to_vec()))
        .collect()
}

fn begin(fetches: &Mutex<Fetches>, env: &Env, bytes: &[u8]) -> Hash32 {
    let hash = Hash32::of(bytes);
    let begun = fetches
        .lock()
        .begin(
            &env.store,
            env.room,
            hash,
            bytes.len() as u64,
            peer(PRODUCER),
            1_000,
        )
        .expect("the fetch begins");
    assert!(matches!(begun, Begun::Started(_)));
    hash
}

fn take(
    fetches: &Mutex<Fetches>,
    env: &Env,
    from: &PeerId,
    hash: &Hash32,
    chunk: &(u32, bool, Vec<u8>),
) -> Result<Taken, LinkRefusal> {
    take_chunk(
        fetches,
        &env.store,
        &env.room,
        from,
        hash,
        (chunk.0, chunk.1, &chunk.2),
    )
}

// ── Serving ─────────────────────────────────────────────────────────────────────────────────

#[test]
fn a_kept_body_goes_out_in_chunks_of_the_bound_that_make_it_again() {
    let env = Env::new();
    for len in [
        0,
        1,
        MAX_CHUNK_BYTES - 1,
        MAX_CHUNK_BYTES,
        MAX_CHUNK_BYTES + 1,
        5 * MAX_CHUNK_BYTES / 2,
    ] {
        let bytes = body(len);
        let hash = env.store.keep(&bytes).expect("kept");
        assert_eq!(hash, Hash32::of(&bytes));
        assert_eq!(env.store.held(&hash), Some(len as u64));
        let mut stream = env.store.stream(&hash, len as u64).expect("opens");
        let mut got = Vec::new();
        let mut seen = Vec::new();
        while let Some(chunk) = stream.next_chunk().expect("reads") {
            assert!(chunk.bytes.len() <= MAX_CHUNK_BYTES);
            seen.push((chunk.seq, chunk.last));
            got.extend(chunk.bytes);
        }
        assert_eq!(got, bytes, "len {len}");
        let expected: Vec<(u32, bool)> = chunks_of(&bytes)
            .into_iter()
            .map(|(seq, last, _)| (seq, last))
            .collect();
        assert_eq!(seen, expected, "only the last chunk is marked, len {len}");
        assert_eq!(stream.next_chunk().expect("ends"), None);
    }
}

#[test]
fn a_body_is_opened_only_at_the_size_its_marker_declares() {
    let env = Env::new();
    let bytes = body(1000);
    let hash = env.store.keep(&bytes).expect("kept");
    assert!(env.store.stream(&hash, 999).is_err());
    assert!(env.store.stream(&hash, 1001).is_err());
    assert!(env.store.stream(&Hash32::of(b"never kept"), 1000).is_err());
    // A file that grew after it was kept ends the stream with an error, never a long body.
    std::fs::OpenOptions::new()
        .append(true)
        .open(env.store.path_of(&hash))
        .expect("opens")
        .write_all(b"tail")
        .expect("appends");
    assert!(env.store.stream(&hash, 1000).is_err());
}

#[test]
fn a_product_above_the_bound_is_kept_nowhere() {
    let env = Env::new();
    let over = vec![0_u8; usize::try_from(MAX_PRODUCT_BYTES).expect("fits") + 1];
    assert!(matches!(env.store.keep(&over), Err(BodyError::TooLarge)));
    assert!(env.files().is_empty(), "{:?}", env.files());
    // The bound itself is a body.
    let exact = vec![9_u8; usize::try_from(MAX_PRODUCT_BYTES).expect("fits")];
    let hash = env.store.keep(&exact).expect("16 MiB exactly is kept");
    assert_eq!(env.store.held(&hash), Some(MAX_PRODUCT_BYTES));
}

#[test]
fn the_files_are_private_and_a_link_is_never_followed() {
    let env = Env::new();
    let hash = env.store.keep(&body(10)).expect("kept");
    let mode = |path: &Path| {
        std::fs::metadata(path)
            .expect("exists")
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode(&env.store.dir()), 0o700);
    assert_eq!(mode(&env.store.path_of(&hash)), 0o600);
    // A link where a body should be is no body.
    let target = env.store.dir().join("elsewhere");
    std::fs::write(&target, body(10)).expect("writes");
    let linked = Hash32::of(b"linked");
    std::os::unix::fs::symlink(&target, env.store.path_of(&linked)).expect("links");
    assert_eq!(env.store.held(&linked), None);
    assert!(env.store.stream(&linked, 10).is_err());
    assert!(env.store.read(&linked, 10).is_err());
}

#[test]
fn every_serve_is_a_local_line_and_the_log_keeps_its_bound() {
    let env = Env::new();
    let hash = Hash32::of(b"served");
    env.store
        .log_serve(5, &peer(OTHER), &hash, 42)
        .expect("logged");
    let path = env.store.room_dir.join(SERVED_LOG);
    let text = std::fs::read_to_string(&path).expect("reads");
    let line: serde_json::Value = serde_json::from_str(text.trim()).expect("one json line");
    assert_eq!(line["at_ms"], 5);
    assert_eq!(line["size"], 42);
    assert_eq!(line["hash"], hash.to_hex());
    assert_eq!(
        std::fs::metadata(&path)
            .expect("exists")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let mut at = 6;
    while std::fs::metadata(&path).expect("exists").len() <= MAX_SERVED_LOG_BYTES {
        env.store
            .log_serve(at, &peer(OTHER), &hash, 42)
            .expect("logged");
        at += 1;
    }
    env.store
        .log_serve(at, &peer(OTHER), &hash, 42)
        .expect("logged past the bound");
    let len = std::fs::metadata(&path).expect("exists").len();
    assert!(len < MAX_SERVED_LOG_BYTES, "the older half went: {len}");
    let text = std::fs::read_to_string(&path).expect("reads");
    assert!(
        text.lines()
            .all(|line| serde_json::from_str::<serde_json::Value>(line).is_ok()),
        "every line is whole"
    );
    let last: serde_json::Value =
        serde_json::from_str(text.lines().last().expect("a line")).expect("json");
    assert_eq!(last["at_ms"], at, "the newest serve is kept");
}

// ── Fetching ────────────────────────────────────────────────────────────────────────────────

#[test]
fn a_body_whole_in_order_and_matching_takes_its_hash_name() {
    let env = Env::new();
    let fetches = Mutex::new(Fetches::default());
    let bytes = body(5 * MAX_CHUNK_BYTES / 2);
    let hash = begin(&fetches, &env, &bytes);
    assert_eq!(
        fetches.lock().state_of(&env.room, &hash),
        Some(BodyState::Fetching)
    );
    let producer = peer(PRODUCER);
    let parts = chunks_of(&bytes);
    for (at, chunk) in parts.iter().enumerate() {
        assert_eq!(
            env.store.held(&hash),
            None,
            "nothing is readable before the end (chunk {at})"
        );
        let taken = take(&fetches, &env, &producer, &hash, chunk).expect("taken");
        assert_eq!(taken == Taken::Whole, at + 1 == parts.len());
    }
    assert_eq!(env.store.held(&hash), Some(bytes.len() as u64));
    assert_eq!(fetches.lock().state_of(&env.room, &hash), None);
    assert_eq!(
        env.files(),
        vec![hash.to_hex()],
        "no temporary file is left"
    );
    let (read, truncated) = env.store.read(&hash, 16).expect("reads");
    assert_eq!(read, bytes[..16]);
    assert!(truncated);
}

#[test]
fn an_altered_body_of_the_right_size_is_deleted_and_never_readable() {
    let env = Env::new();
    let fetches = Mutex::new(Fetches::default());
    let bytes = body(MAX_CHUNK_BYTES + 10);
    let hash = begin(&fetches, &env, &bytes);
    let mut altered = bytes.clone();
    altered[MAX_CHUNK_BYTES + 3] ^= 1;
    let producer = peer(PRODUCER);
    let parts = chunks_of(&altered);
    assert_eq!(
        take(&fetches, &env, &producer, &hash, &parts[0]),
        Ok(Taken::More)
    );
    assert_eq!(
        take(&fetches, &env, &producer, &hash, &parts[1]),
        Err(LinkRefusal::Malformed)
    );
    assert_eq!(env.store.held(&hash), None);
    assert!(env.files().is_empty(), "{:?}", env.files());
    assert_eq!(
        fetches.lock().state_of(&env.room, &hash),
        Some(BodyState::Mismatch)
    );
}

#[test]
fn a_chunk_out_of_order_past_the_size_or_short_ends_the_fetch_with_nothing_kept() {
    let bytes = body(2 * MAX_CHUNK_BYTES);
    let parts = chunks_of(&bytes);
    let cases: Vec<(&str, Vec<(u32, bool, Vec<u8>)>)> = vec![
        ("a chunk skipped", vec![parts[1].clone()]),
        ("a chunk repeated", vec![parts[0].clone(), parts[0].clone()]),
        (
            "past the declared size",
            vec![parts[0].clone(), (1, false, vec![0; MAX_CHUNK_BYTES + 1])],
        ),
        (
            "the last chunk too soon",
            vec![(0, true, parts[0].2.clone())],
        ),
        (
            "no last mark where the size is reached",
            vec![parts[0].clone(), (1, false, parts[1].2.clone())],
        ),
    ];
    for (label, sent) in cases {
        let env = Env::new();
        let fetches = Mutex::new(Fetches::default());
        let hash = begin(&fetches, &env, &bytes);
        let producer = peer(PRODUCER);
        let outcome = sent
            .iter()
            .map(|chunk| take(&fetches, &env, &producer, &hash, chunk))
            .last()
            .expect("a chunk");
        assert_eq!(outcome, Err(LinkRefusal::Malformed), "{label}");
        assert!(env.files().is_empty(), "{label}: {:?}", env.files());
        assert_eq!(
            fetches.lock().state_of(&env.room, &hash),
            Some(BodyState::Mismatch),
            "{label}"
        );
    }
}

#[test]
fn a_chunk_nobody_asked_for_or_from_another_member_stores_nothing() {
    let env = Env::new();
    let fetches = Mutex::new(Fetches::default());
    let bytes = body(100);
    let hash = Hash32::of(&bytes);
    let chunk = (0, true, bytes.clone());
    // No fetch was begun: not even the directory is made.
    assert_eq!(
        take(&fetches, &env, &peer(PRODUCER), &hash, &chunk),
        Err(LinkRefusal::NotAuthorized)
    );
    assert!(env.files().is_empty());
    assert!(!env.store.dir().exists());
    // A fetch from the producer takes nothing from another member, and stays running.
    begin(&fetches, &env, &bytes);
    assert_eq!(
        take(&fetches, &env, &peer(OTHER), &hash, &chunk),
        Err(LinkRefusal::NotAuthorized)
    );
    assert_eq!(
        fetches.lock().state_of(&env.room, &hash),
        Some(BodyState::Fetching)
    );
    assert_eq!(env.store.held(&hash), None);
    // A chunk of another hash is nobody's.
    assert_eq!(
        take(
            &fetches,
            &env,
            &peer(PRODUCER),
            &Hash32::of(b"other"),
            &chunk
        ),
        Err(LinkRefusal::NotAuthorized)
    );
    // The producer's own chunk then completes it.
    assert_eq!(
        take(&fetches, &env, &peer(PRODUCER), &hash, &chunk),
        Ok(Taken::Whole)
    );
}

#[test]
fn a_chunk_after_the_end_is_nobodys() {
    let env = Env::new();
    let fetches = Mutex::new(Fetches::default());
    let bytes = body(10);
    let hash = begin(&fetches, &env, &bytes);
    let chunk = (0, true, bytes);
    let producer = peer(PRODUCER);
    assert_eq!(
        take(&fetches, &env, &producer, &hash, &chunk),
        Ok(Taken::Whole)
    );
    assert_eq!(
        take(&fetches, &env, &producer, &hash, &chunk),
        Err(LinkRefusal::NotAuthorized),
        "a second copy of the last chunk is not a second body"
    );
}

#[test]
fn fetches_begun_at_once_are_bounded_and_an_ended_one_frees_its_place() {
    let env = Env::new();
    let mut fetches = Fetches::default();
    let sizes: Vec<Vec<u8>> = (0..=MAX_FETCHES_IN_FLIGHT)
        .map(|at| body(10 + at))
        .collect();
    for bytes in &sizes[..MAX_FETCHES_IN_FLIGHT] {
        fetches
            .begin(
                &env.store,
                env.room,
                Hash32::of(bytes),
                bytes.len() as u64,
                peer(PRODUCER),
                1,
            )
            .expect("within the bound");
    }
    let extra = &sizes[MAX_FETCHES_IN_FLIGHT];
    let hash = Hash32::of(extra);
    let begin_extra = |fetches: &mut Fetches| {
        fetches.begin(
            &env.store,
            env.room,
            hash,
            extra.len() as u64,
            peer(PRODUCER),
            2,
        )
    };
    assert!(matches!(
        begin_extra(&mut fetches),
        Err(RoomRefusal::FetchBusy)
    ));
    assert_eq!(
        env.files().len(),
        MAX_FETCHES_IN_FLIGHT,
        "the refused fetch made no file"
    );
    fetches.end(&env.room, &Hash32::of(&sizes[0]), BodyState::Unavailable);
    assert!(begin_extra(&mut fetches).is_ok());
    // The same fetch asked again joins the running one: no second file, no second place.
    assert!(matches!(begin_extra(&mut fetches), Ok(Begun::Joined(_))));
}

#[test]
fn what_is_remembered_of_ended_fetches_is_bounded() {
    let env = Env::new();
    let mut fetches = Fetches::default();
    for at in 0..(MAX_TRACKED_FETCHES + 10) {
        let bytes = body(10 + at);
        let hash = Hash32::of(&bytes);
        fetches
            .begin(
                &env.store,
                env.room,
                hash,
                bytes.len() as u64,
                peer(PRODUCER),
                i64::try_from(at).expect("small"),
            )
            .expect("an ended fetch gives way");
        fetches.end(&env.room, &hash, BodyState::Unavailable);
    }
    assert!(fetches.map.len() <= MAX_TRACKED_FETCHES);
    assert!(env.files().is_empty(), "ended fetches keep no file");
}

#[test]
fn a_cancelled_fetch_leaves_nothing_and_wakes_its_waiter() {
    let env = Env::new();
    let fetches = Mutex::new(Fetches::default());
    let bytes = body(MAX_CHUNK_BYTES + 1);
    let hash = Hash32::of(&bytes);
    let Begun::Started(ended) = fetches
        .lock()
        .begin(
            &env.store,
            env.room,
            hash,
            bytes.len() as u64,
            peer(PRODUCER),
            1,
        )
        .expect("begins")
    else {
        panic!("a new fetch");
    };
    let parts = chunks_of(&bytes);
    take(&fetches, &env, &peer(PRODUCER), &hash, &parts[0]).expect("first chunk");
    assert_eq!(env.files().len(), 1);
    assert!(!*ended.borrow());
    fetches.lock().cancel(&env.room, &hash);
    assert!(*ended.borrow(), "the waiter is told");
    assert!(env.files().is_empty());
    assert_eq!(fetches.lock().state_of(&env.room, &hash), None);
    assert_eq!(
        take(&fetches, &env, &peer(PRODUCER), &hash, &parts[1]),
        Err(LinkRefusal::NotAuthorized),
        "a late chunk of a cancelled fetch stores nothing"
    );
}

#[test]
fn a_temporary_file_nobody_owns_is_swept_and_a_running_one_is_not() {
    let env = Env::new();
    let fetches = Mutex::new(Fetches::default());
    let running = begin(&fetches, &env, &body(30));
    // A crash left one behind.
    let stale = Hash32::of(b"stale");
    std::fs::write(env.store.temp_of(&stale), b"half").expect("writes");
    let bytes = body(31);
    let next = Hash32::of(&bytes);
    fetches
        .lock()
        .begin(
            &env.store,
            env.room,
            next,
            bytes.len() as u64,
            peer(PRODUCER),
            1,
        )
        .expect("begins");
    let names = env.files();
    assert!(
        !names.contains(&format!("{TEMP_PREFIX}{}", stale.to_hex())),
        "{names:?}"
    );
    assert!(
        names.contains(&format!("{TEMP_PREFIX}{}", running.to_hex())),
        "{names:?}"
    );
    assert!(
        names.contains(&format!("{TEMP_PREFIX}{}", next.to_hex())),
        "{names:?}"
    );
}

// ── Reading and the quota ───────────────────────────────────────────────────────────────────

#[test]
fn a_read_is_of_the_verified_body_or_of_nothing() {
    let env = Env::new();
    let bytes = body(100);
    let hash = env.store.keep(&bytes).expect("kept");
    let (head, truncated) = env.store.read(&hash, 100).expect("reads");
    assert_eq!((head, truncated), (bytes.clone(), false));
    let (head, truncated) = env.store.read(&hash, 99).expect("reads");
    assert_eq!((head.len(), truncated), (99, true));
    // The disk changed under it, same size: no byte of it is returned, and it is deleted.
    let mut altered = bytes;
    altered[50] ^= 1;
    std::fs::write(env.store.path_of(&hash), &altered).expect("writes");
    std::fs::set_permissions(
        env.store.path_of(&hash),
        std::fs::Permissions::from_mode(0o600),
    )
    .expect("mode");
    assert!(matches!(
        env.store.read(&hash, 100),
        Err(BodyError::Mismatch)
    ));
    assert_eq!(env.store.held(&hash), None);
}

#[test]
fn the_quota_deletes_the_oldest_fetched_body_and_never_a_protected_one() {
    let env = Env::new();
    let mut hashes = Vec::new();
    for at in 0..4_usize {
        let bytes = body(100 + at);
        let hash = env.store.keep(&bytes).expect("kept");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(env.store.path_of(&hash))
            .expect("opens");
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + at as u64))
            .expect("age");
        hashes.push(hash);
    }
    // Over by a little: the oldest unprotected goes.
    let keep = HashSet::from([hashes[0]]);
    env.store.evict(&keep, 100 + 101 + 102 + 103 - 1);
    assert_eq!(
        env.store.held(&hashes[0]),
        Some(100),
        "protected, though oldest"
    );
    assert_eq!(env.store.held(&hashes[1]), None, "the oldest of the rest");
    assert!(env.store.held(&hashes[2]).is_some());
    // A quota of nothing leaves what is protected and nothing else.
    env.store.evict(&keep, 0);
    assert_eq!(env.files(), vec![hashes[0].to_hex()]);
}
