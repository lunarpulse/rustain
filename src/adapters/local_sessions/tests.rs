//! Story 27.1 Task 1 witnesses: discovery through the production registry,
//! listener and lister, with only the turn owner faked (a flag standing in for
//! the daemon's turn mutex; the real mutex is witnessed by the daemon e2e test).
//!
//! The mapped-two-UID witness of AC2 needs a user namespace and is not run here;
//! the production credential check is driven with a foreign expected UID instead.

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::lister::{self, Incomplete, Listing};
use super::registry::{self, Incarnation, Publication};
use super::server::{MeshConfig, MeshListener, StatusSource};
use super::wire::{self, Hello, OP_STATUS, SessionState, StatusReply, VERSION};
use super::{MAX_CANDIDATES, MAX_FRAME_BYTES, MAX_MESH_HANDLERS, fsx};
use crate::domain::models::conversation_delivery::LocalPrincipal;

struct TurnFlag(AtomicBool);

#[async_trait]
impl StatusSource for TurnFlag {
    async fn state(&self) -> SessionState {
        if self.0.load(Ordering::Acquire) {
            SessionState::Busy
        } else {
            SessionState::Idle
        }
    }
}

/// One live, published daemon presence built from the production pieces.
struct Live {
    incarnation: Arc<Incarnation>,
    publication: Publication,
    mesh: MeshListener,
    turn: Arc<TurnFlag>,
    dir: PathBuf,
}

impl Live {
    async fn start(base: &Path) -> Self {
        Self::start_with(base, MeshConfig::default(), std::process::id()).await
    }

    async fn start_with(base: &Path, config: MeshConfig, pid: u32) -> Self {
        let incarnation = Arc::new(Incarnation::new());
        let (publication, listener) = Publication::create(base, &incarnation).expect("create");
        let turn = Arc::new(TurnFlag(AtomicBool::new(false)));
        let mesh = MeshListener::spawn_with(
            listener,
            config,
            incarnation.clone(),
            turn.clone(),
            None,
            Arc::new(publication.registry_root().expect("root")),
            Arc::new(Semaphore::new(MAX_MESH_HANDLERS)),
        );
        publication
            .publish(&incarnation, pid, &test_scope())
            .expect("publish");
        let dir = base.join(format!("s-{}", incarnation.selector()));
        Self {
            incarnation,
            publication,
            mesh,
            turn,
            dir,
        }
    }

    fn selector(&self) -> String {
        self.incarnation.selector()
    }

    fn set_busy(&self, busy: bool) {
        self.turn.0.store(busy, Ordering::Release);
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("mesh.sock")
    }

    /// Graceful exit: withdraw, then stop serving.
    async fn exit(mut self) {
        self.publication.withdraw();
        self.mesh.shutdown().await;
    }
}

/// The stable scope every registration here carries.
fn test_scope() -> LocalPrincipal {
    LocalPrincipal::parse(format!("session-{}", "ab".repeat(16))).unwrap()
}

fn base() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("rustain").join("sessions");
    (tmp, base)
}

async fn list(base: &Path) -> Listing {
    lister::list(base, None, &CancellationToken::new())
        .await
        .expect("a safe registry lists")
}

fn selectors(listing: &Listing) -> Vec<String> {
    listing
        .rows
        .iter()
        .map(|row| row.selector.clone())
        .collect()
}

fn sorted(mut selectors: Vec<String>) -> Vec<String> {
    selectors.sort();
    selectors
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < end, "condition not reached in time");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

fn hello_bytes(v: u32, op: &str) -> Vec<u8> {
    serde_json::to_vec(&Hello {
        v,
        op: op.to_owned(),
        nonce: "ab".repeat(32),
    })
    .unwrap()
}

/// Connect, send one framed request, and return every byte the server wrote
/// before it closed.
async fn raw_exchange(socket: &Path, request: &[u8]) -> Vec<u8> {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    let _ = wire::write_frame(&mut stream, request).await;
    let mut written = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut written)).await;
    written
}

/// Assert `a` was skipped, `b` is listed, and the listing is still complete.
fn assert_only(listing: &Listing, healthy: &Live) {
    assert_eq!(selectors(listing), vec![healthy.selector()], "{listing:?}");
    assert!(
        listing.is_complete(),
        "a bad candidate is skipped, not incomplete"
    );
}

// ── AC1: live users, opt-in, metadata only ──────────────────────────────────

#[tokio::test]
async fn two_live_sessions_are_listed_with_only_selector_and_state() {
    let (_tmp, base) = base();
    let a = Live::start(&base).await;
    let b = Live::start(&base).await;

    let listing = list(&base).await;
    assert_eq!(
        sorted(selectors(&listing)),
        sorted(vec![a.selector(), b.selector()])
    );
    assert!(listing.is_complete());

    let json: serde_json::Value = serde_json::from_str(&lister::render_json(&listing)).unwrap();
    let mut keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    assert_eq!(keys, ["complete", "sessions"]);
    for row in json["sessions"].as_array().unwrap() {
        let mut fields: Vec<&str> = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort();
        assert_eq!(fields, ["selector", "state"], "only the allowlisted fields");
    }
    let text = lister::render_text(&listing);
    let rendered = format!("{text}{json}");
    let tmp_path = base
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    for secret in [tmp_path.as_str(), "mesh.sock", "registration", "token"] {
        assert!(
            !rendered.contains(secret),
            "{secret} must not reach any output"
        );
    }
    a.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn state_follows_the_turn_owner_independently_per_session() {
    let (_tmp, base) = base();
    let a = Live::start(&base).await;
    let b = Live::start(&base).await;
    let states = |listing: &Listing| {
        listing
            .rows
            .iter()
            .map(|row| (row.selector.clone(), row.state))
            .collect::<std::collections::BTreeMap<_, _>>()
    };

    let idle = states(&list(&base).await);
    assert_eq!(idle[&a.selector()], SessionState::Idle);
    assert_eq!(idle[&b.selector()], SessionState::Idle);

    b.set_busy(true);
    let busy = states(&list(&base).await);
    assert_eq!(busy[&b.selector()], SessionState::Busy);
    assert_eq!(
        busy[&a.selector()],
        SessionState::Idle,
        "A is unaffected by B's turn"
    );

    b.set_busy(false);
    assert_eq!(
        states(&list(&base).await)[&b.selector()],
        SessionState::Idle
    );
    a.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn a_stopped_session_disappears_and_its_selector_never_selects_the_replacement() {
    let (_tmp, base) = base();
    let a = Live::start(&base).await;
    let b = Live::start(&base).await;
    let old = b.selector();
    b.exit().await;

    let after_stop = list(&base).await;
    assert_eq!(selectors(&after_stop), vec![a.selector()]);

    let replacement = Live::start(&base).await;
    assert_ne!(
        replacement.selector(),
        old,
        "a restart is a fresh incarnation"
    );
    let listing = list(&base).await;
    assert!(!selectors(&listing).contains(&old));
    assert_eq!(
        sorted(selectors(&listing)),
        sorted(vec![a.selector(), replacement.selector()])
    );
    a.exit().await;
    replacement.exit().await;
}

#[tokio::test]
async fn absence_is_an_empty_complete_list_and_creates_nothing() {
    let (tmp, base) = base();
    let listing = list(&base).await;
    assert!(listing.rows.is_empty());
    assert!(listing.is_complete());
    assert_eq!(lister::render_text(&listing), "No live sessions.\n");
    assert!(
        !tmp.path().join("rustain").exists(),
        "listing must not create the registry"
    );
}

#[tokio::test]
async fn the_tool_marks_only_the_asking_sessions_own_row() {
    use super::tool::SessionTools;
    use crate::domain::ports::ToolSetPort;

    let (_tmp, base) = base();
    let a = Live::start(&base).await;
    let b = Live::start(&base).await;
    let tools = SessionTools::wrap(
        Arc::new(crate::adapters::noop::NoOpToolSet),
        super::SessionsBinding {
            base: base.clone(),
            selector: super::OwnSelector::new(a.selector()),
            send: super::send_tool::SendSlot::default(),
        },
    );
    assert!(
        tools
            .available_tools()
            .iter()
            .any(|tool| tool.name == crate::domain::models::LIST_SESSIONS_TOOL_NAME)
    );
    let result = tools
        .execute_with_id(
            crate::domain::models::LIST_SESSIONS_TOOL_NAME,
            "call-1",
            serde_json::json!({}),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert!(!result.is_error, "{}", result.content);
    let parsed: serde_json::Value = serde_json::from_str(&result.content).unwrap();
    let rows = parsed["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        let own = row["selector"] == a.selector().as_str();
        assert_eq!(row.get("self").is_some(), own, "{row}");
    }
    assert!(
        tools
            .execute("Read", serde_json::json!({}), CancellationToken::new())
            .await
            .is_err(),
        "other tools reach the wrapped set untouched"
    );
    assert_eq!(
        crate::domain::models::risk_for_builtin(crate::domain::models::LIST_SESSIONS_TOOL_NAME),
        crate::domain::models::ToolRisk::Safe
    );
    a.exit().await;
    b.exit().await;
}

/// A message to another session is an outward act: it is classed like the paired peer
/// send, prompts the writer in the daemon's permanent normal mode (also for a turn whose
/// context is the model's own, which the taint rule asks about again), and is refused in
/// plan mode. Listing stays free.
#[tokio::test]
async fn sending_a_session_message_is_an_elevated_act_like_a_peer_send() {
    use crate::adapters::security_adapter::HeadlessSecurityAdapter;
    use crate::domain::models::taint::ProvenanceTag;
    use crate::domain::models::{
        PermissionMode, SEND_SESSION_MESSAGE_TOOL_NAME, ToolRisk, risk_for_builtin,
    };
    use crate::domain::services::permission_chain::{
        PermissionDecision, check_with_source_and_provenance, mode_risk_outcome,
    };

    assert_eq!(
        risk_for_builtin(SEND_SESSION_MESSAGE_TOOL_NAME),
        risk_for_builtin(crate::adapters::rap::CONVERSATION_TOOL_NAME)
    );
    assert_eq!(
        risk_for_builtin(SEND_SESSION_MESSAGE_TOOL_NAME),
        ToolRisk::Elevated
    );
    assert_eq!(
        mode_risk_outcome(PermissionMode::Plan, ToolRisk::Elevated),
        Some(false),
        "plan mode refuses it"
    );
    let workspace = tempfile::tempdir().unwrap();
    let security = HeadlessSecurityAdapter::new(workspace.path().to_path_buf());
    let input = serde_json::json!({ "session": "0".repeat(32), "text": "hello" });
    for provenance in [ProvenanceTag::UserOriginated, ProvenanceTag::SelfOriginated] {
        let decision = check_with_source_and_provenance(
            &security,
            SEND_SESSION_MESSAGE_TOOL_NAME,
            &input,
            None,
            None,
            &crate::adapters::noop::NoOpToolSet,
            None,
            provenance,
        )
        .await;
        assert!(
            matches!(decision, PermissionDecision::Prompt { .. }),
            "{provenance:?}: {decision:?}"
        );
    }
}

// ── AC2: same account only; permissions; unsafe roots ───────────────────────

#[tokio::test]
async fn directories_are_0700_and_files_and_socket_0600() {
    let (_tmp, base) = base();
    let a = Live::start(&base).await;
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode(&base), 0o700);
    assert_eq!(mode(&a.dir), 0o700);
    for file in ["token", "registration.json", "lock", "mesh.sock"] {
        assert_eq!(mode(&a.dir.join(file)), 0o600, "{file}");
    }
    assert!(std::fs::metadata(a.dir.join("token")).unwrap().is_file());
    assert!(
        !std::fs::read_to_string(a.dir.join("registration.json"))
            .unwrap()
            .contains(base.to_str().unwrap()),
        "the descriptor holds no path"
    );
    a.exit().await;
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn private_dir(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    chmod(path, 0o700);
}

async fn listing_is_refused(base: &Path) -> bool {
    lister::list(base, None, &CancellationToken::new())
        .await
        .is_err()
}

#[tokio::test]
async fn a_permissive_registry_root_is_refused_for_listing_and_publishing() {
    let (_tmp, base) = base();
    let a = Live::start(&base).await;
    chmod(&base, 0o755);
    assert!(listing_is_refused(&base).await);
    assert!(Publication::create(&base, &Incarnation::new()).is_err());
    chmod(&base, 0o700);
    assert_eq!(selectors(&list(&base).await), vec![a.selector()]);
    a.exit().await;
}

#[tokio::test]
async fn an_ancestor_another_account_could_replace_entries_in_is_refused() {
    let (tmp, base) = base();
    let a = Live::start(&base).await;
    chmod(&tmp.path().join("rustain"), 0o777);
    assert!(listing_is_refused(&base).await);
    assert!(registry::open_root(&base, true, fsx::overflow_uid()).is_err());
    chmod(&tmp.path().join("rustain"), 0o700);
    a.exit().await;
}

#[tokio::test]
async fn a_link_or_a_file_where_the_registry_should_be_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    private_dir(&real);

    let linked = tmp.path().join("linked").join("rustain");
    private_dir(&linked);
    symlink(&real, linked.join("sessions")).unwrap();
    assert!(listing_is_refused(&linked.join("sessions")).await);
    assert!(Publication::create(&linked.join("sessions"), &Incarnation::new()).is_err());
    assert!(
        std::fs::read_dir(&real).unwrap().next().is_none(),
        "nothing was created through the link"
    );

    let filed = tmp.path().join("filed").join("rustain");
    private_dir(&filed);
    std::fs::write(filed.join("sessions"), b"not a directory").unwrap();
    assert!(listing_is_refused(&filed.join("sessions")).await);
    assert!(Publication::create(&filed.join("sessions"), &Incarnation::new()).is_err());
    assert_eq!(
        std::fs::read(filed.join("sessions")).unwrap(),
        b"not a directory"
    );
}

// ── AC3 (discovery portions): a selector is not authority ───────────────────

#[tokio::test]
async fn a_descriptor_symlink_is_refused_without_touching_its_target() {
    let (tmp, base) = base();
    let a = Live::start(&base).await;
    let b = Live::start(&base).await;
    let decoy = tmp.path().join("decoy.json");
    std::fs::copy(a.dir.join("registration.json"), &decoy).unwrap();
    chmod(&decoy, 0o600);
    std::fs::remove_file(a.dir.join("registration.json")).unwrap();
    symlink(&decoy, a.dir.join("registration.json")).unwrap();
    let before = std::fs::read(&decoy).unwrap();

    assert_only(&list(&base).await, &b);
    assert_eq!(
        std::fs::read(&decoy).unwrap(),
        before,
        "the decoy is untouched"
    );
    a.exit().await;
    b.exit().await;
    assert!(decoy.exists(), "withdrawal never deletes an unrelated file");
}

#[tokio::test]
async fn a_token_symlink_is_refused() {
    let (tmp, base) = base();
    let a = Live::start(&base).await;
    let b = Live::start(&base).await;
    let decoy = tmp.path().join("decoy-token");
    std::fs::write(&decoy, b"seed").unwrap();
    chmod(&decoy, 0o600);
    std::fs::remove_file(a.dir.join("token")).unwrap();
    symlink(&decoy, a.dir.join("token")).unwrap();
    assert_only(&list(&base).await, &b);
    assert_eq!(std::fs::read(&decoy).unwrap(), b"seed");
    a.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn a_permissive_entry_directory_or_file_is_refused() {
    let (_tmp, base) = base();
    let b = Live::start(&base).await;

    let loose_dir = Live::start(&base).await;
    chmod(&loose_dir.dir, 0o755);
    assert_only(&list(&base).await, &b);
    chmod(&loose_dir.dir, 0o700);
    loose_dir.exit().await;

    let loose_file = Live::start(&base).await;
    chmod(&loose_file.dir.join("registration.json"), 0o644);
    assert_only(&list(&base).await, &b);
    chmod(&loose_file.dir.join("registration.json"), 0o600);
    chmod(&loose_file.socket(), 0o666);
    assert_only(&list(&base).await, &b);
    chmod(&loose_file.socket(), 0o600);
    loose_file.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn a_non_socket_where_the_socket_should_be_is_refused_and_left_alone() {
    let (_tmp, base) = base();
    let a = Live::start(&base).await;
    let b = Live::start(&base).await;
    std::fs::remove_file(a.socket()).unwrap();
    std::fs::write(a.socket(), b"decoy").unwrap();
    chmod(&a.socket(), 0o600);
    assert_only(&list(&base).await, &b);
    assert_eq!(std::fs::read(a.socket()).unwrap(), b"decoy");
    a.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn hostile_or_mismatched_registrations_are_skipped_without_echo() {
    let (_tmp, base) = base();
    let a = Live::start(&base).await;
    let b = Live::start(&base).await;
    let genuine = std::fs::read_to_string(a.dir.join("registration.json")).unwrap();
    let hostile = [
        "x".repeat(5000),
        "not json at all".to_owned(),
        genuine.replace("\"v\":2", "\"v\":2,\"extra\":true"),
        // Format 1 carried no scope: skipped as unrecognized, whatever else it holds.
        genuine.replace("\"v\":2", "\"v\":1"),
        genuine.replace("session-", "session-X"),
        genuine.replace("session-", "other-"),
        genuine.replace(&"ab".repeat(16), &"AB".repeat(16)),
        genuine.replace(&a.selector(), &"0".repeat(32)),
        genuine.replace("\"pid\":", "\"pid\":0,\"was\":"),
    ];
    for body in hostile {
        std::fs::write(a.dir.join("registration.json"), body).unwrap();
        assert_only(&list(&base).await, &b);
    }
    std::fs::write(a.dir.join("registration.json"), genuine).unwrap();
    assert_eq!(
        list(&base).await.rows.len(),
        2,
        "the genuine descriptor lists again"
    );
    a.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn a_stale_record_is_skipped_and_never_probed_as_a_session() {
    let (_tmp, base) = base();
    let mut stale = Live::start(&base).await;
    let b = Live::start(&base).await;
    // A crash: nothing listens any more, the registration and a socket file remain.
    // The dead endpoint is a bound socket that never called `listen`, so refusal does
    // not depend on every copy of a once-listening descriptor being closed: another
    // test's fork can hold such a copy until its exec and keep the old socket alive.
    stale.mesh.shutdown().await;
    std::fs::remove_file(stale.socket()).unwrap();
    bind_without_listening(&stale.socket());
    assert!(stale.dir.join("registration.json").exists());
    let listing = list(&base).await;
    assert_only(&listing, &b);
    stale.exit().await;
    b.exit().await;
}

/// A stream socket file that exists, is 0600, and refuses every connection.
fn bind_without_listening(path: &Path) {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: a fresh descriptor is wrapped at once; the zeroed `sockaddr_un` is
    // filled with a NUL-terminated path shorter than `sun_path`, and the length
    // passed to `bind` is the structure's size.
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
        let _owned = OwnedFd::from_raw_fd(fd);
        let mut address: libc::sockaddr_un = std::mem::zeroed();
        address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = path.as_os_str().as_bytes();
        assert!(bytes.len() < address.sun_path.len());
        for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
            *slot = *byte as libc::c_char;
        }
        let bound = libc::bind(
            fd,
            std::ptr::addr_of!(address).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        );
        assert_eq!(bound, 0, "bind: {}", std::io::Error::last_os_error());
    }
    chmod(path, 0o600);
}

#[tokio::test]
async fn a_registration_whose_pid_is_not_the_listening_process_is_refused() {
    let (_tmp, base) = base();
    let wrong_pid = Live::start_with(&base, MeshConfig::default(), std::process::id() + 1).await;
    let b = Live::start(&base).await;
    assert_only(&list(&base).await, &b);
    wrong_pid.exit().await;
    b.exit().await;
}

#[tokio::test]
async fn the_right_process_answering_with_the_wrong_key_is_refused() {
    let (_tmp, base) = base();
    let genuine = Arc::new(Incarnation::new());
    let (publication, listener) = Publication::create(&base, &genuine).unwrap();
    // Same process, same PID, same advertised selector, but not the pinned key.
    let mesh = MeshListener::spawn_with(
        listener,
        MeshConfig::default(),
        Arc::new(genuine.impostor_of()),
        Arc::new(TurnFlag(AtomicBool::new(false))),
        None,
        Arc::new(publication.registry_root().expect("root")),
        Arc::new(Semaphore::new(MAX_MESH_HANDLERS)),
    );
    publication
        .publish(&genuine, std::process::id(), &test_scope())
        .unwrap();
    let healthy = Live::start(&base).await;

    let listing = list(&base).await;
    assert_only(&listing, &healthy);
    let mut mesh = mesh;
    mesh.shutdown().await;
    healthy.exit().await;
}

#[tokio::test]
async fn a_forged_idle_reply_and_a_replayed_reply_are_never_rows() {
    let (_tmp, base) = base();
    let incarnation = Arc::new(Incarnation::new());
    let (publication, listener) = Publication::create(&base, &incarnation).unwrap();
    publication
        .publish(&incarnation, std::process::id(), &test_scope())
        .unwrap();
    let selector = incarnation.selector();
    let signer = incarnation.clone();
    // Connection 1 is answered genuinely (and recorded); every later one replays
    // that recorded reply, and a forged idle reply with a bogus signature is
    // served on a second decoy listener below.
    let task = tokio::spawn(async move {
        let mut recorded: Option<Vec<u8>> = None;
        while let Ok((mut stream, _)) = listener.accept().await {
            let Ok(body) = wire::read_frame(&mut stream).await else {
                continue;
            };
            let reply = match &recorded {
                Some(old) => old.clone(),
                None => {
                    let hello: Hello = serde_json::from_slice(&body).unwrap();
                    let nonce = wire::decode_hex::<32>(&hello.nonce).unwrap();
                    let sig = signer.sign(&wire::challenge(
                        &nonce,
                        &signer.selector(),
                        SessionState::Idle,
                    ));
                    let reply = serde_json::to_vec(&StatusReply {
                        v: VERSION,
                        selector: signer.selector(),
                        state: "idle".to_owned(),
                        sig: hex::encode(sig),
                    })
                    .unwrap();
                    recorded = Some(reply.clone());
                    reply
                }
            };
            let _ = wire::write_frame(&mut stream, &reply).await;
        }
    });
    assert_eq!(
        selectors(&list(&base).await),
        vec![selector.clone()],
        "genuine control"
    );
    let replayed = list(&base).await;
    assert!(
        replayed.rows.is_empty(),
        "a replayed reply does not match the fresh nonce"
    );
    assert!(replayed.is_complete());
    task.abort();
    drop(publication);

    let forged = Arc::new(Incarnation::new());
    let (forged_publication, forged_listener) = Publication::create(&base, &forged).unwrap();
    forged_publication
        .publish(&forged, std::process::id(), &test_scope())
        .unwrap();
    let forged_selector = forged.selector();
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = forged_listener.accept().await {
            let _ = wire::read_frame(&mut stream).await;
            let reply = serde_json::to_vec(&StatusReply {
                v: VERSION,
                selector: forged_selector.clone(),
                state: "idle".to_owned(),
                sig: "00".repeat(64),
            })
            .unwrap();
            let _ = wire::write_frame(&mut stream, &reply).await;
        }
    });
    assert!(
        list(&base).await.rows.is_empty(),
        "an unsigned idle claim is not a row"
    );
    task.abort();
}

// ── Credentials, framing and capacity at the listener ───────────────────────

#[tokio::test]
async fn a_foreign_credential_gets_no_metadata_and_the_same_uid_control_does() {
    let (_tmp, base) = base();
    let foreign = Live::start_with(
        &base,
        MeshConfig {
            expected_uid: fsx::euid().wrapping_add(1),
            ..MeshConfig::default()
        },
        std::process::id(),
    )
    .await;
    let control = Live::start(&base).await;

    let refused = raw_exchange(&foreign.socket(), &hello_bytes(VERSION, OP_STATUS)).await;
    assert!(
        refused.is_empty(),
        "no byte reaches a peer with another UID: {refused:?}"
    );
    let answered = raw_exchange(&control.socket(), &hello_bytes(VERSION, OP_STATUS)).await;
    assert!(!answered.is_empty(), "the same-UID control is answered");

    let listing = list(&base).await;
    assert_eq!(selectors(&listing), vec![control.selector()]);
    assert_eq!(listing.incomplete, vec![Incomplete::Refused]);
    foreign.exit().await;
    control.exit().await;
}

#[tokio::test]
async fn unknown_versions_operations_and_oversized_frames_close_unanswered() {
    let (_tmp, base) = base();
    let a = Live::start(&base).await;
    let socket = a.socket();
    assert!(
        raw_exchange(&socket, &hello_bytes(VERSION + 1, OP_STATUS))
            .await
            .is_empty()
    );
    for op in ["send", "attach", "decide_held", "watch"] {
        assert!(
            raw_exchange(&socket, &hello_bytes(VERSION, op))
                .await
                .is_empty(),
            "a listing client cannot ask for {op}"
        );
    }
    assert!(
        raw_exchange(&socket, b"{\"v\":1,\"op\":\"status\"}")
            .await
            .is_empty()
    );

    // A declared length above the cap is refused before its body is read or allocated.
    let mut stream = UnixStream::connect(&socket).await.unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut stream, &u32::MAX.to_be_bytes())
        .await
        .unwrap();
    let mut written = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut written)).await;
    assert!(written.is_empty());
    let header = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes();
    let mut reader: &[u8] = &header;
    let error = wire::read_frame(&mut reader).await.unwrap_err();
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::InvalidData,
        "refused on the header alone"
    );

    assert!(
        !raw_exchange(&socket, &hello_bytes(VERSION, OP_STATUS))
            .await
            .is_empty()
    );
    a.exit().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_paused_listers_cap_handlers_and_the_next_is_refused_silently() {
    let (_tmp, base) = base();
    let a = Live::start_with(
        &base,
        MeshConfig {
            handshake_deadline: Duration::from_secs(60),
            ..MeshConfig::default()
        },
        std::process::id(),
    )
    .await;
    let stats = a.mesh.stats();
    let mut held = Vec::new();
    for _ in 0..MAX_MESH_HANDLERS {
        held.push(UnixStream::connect(a.socket()).await.unwrap());
    }
    wait_until(|| stats.active() == MAX_MESH_HANDLERS).await;

    let refused = raw_exchange(&a.socket(), &hello_bytes(VERSION, OP_STATUS)).await;
    assert!(refused.is_empty(), "no metadata on a capacity refusal");
    let listing = list(&base).await;
    assert!(listing.rows.is_empty());
    assert_eq!(
        listing.incomplete,
        vec![Incomplete::Refused],
        "an incomplete listing, not an empty success"
    );
    assert_eq!(stats.high_water(), MAX_MESH_HANDLERS);
    assert_eq!(stats.refused(), 2);

    // Releasing one connection frees its slot without restarting the daemon.
    drop(held.pop());
    wait_until(|| stats.active() == MAX_MESH_HANDLERS - 1).await;
    let recovered = list(&base).await;
    assert_eq!(selectors(&recovered), vec![a.selector()]);
    assert!(recovered.is_complete());
    assert!(stats.high_water() <= MAX_MESH_HANDLERS);
    drop(held);
    a.exit().await;
}

#[tokio::test]
async fn an_expired_handshake_deadline_frees_its_slot() {
    let (_tmp, base) = base();
    let a = Live::start_with(
        &base,
        MeshConfig {
            handshake_deadline: Duration::from_millis(100),
            ..MeshConfig::default()
        },
        std::process::id(),
    )
    .await;
    let stats = a.mesh.stats();
    let _silent = UnixStream::connect(a.socket()).await.unwrap();
    wait_until(|| stats.high_water() == 1).await;
    wait_until(|| stats.active() == 0).await;
    assert_eq!(selectors(&list(&base).await), vec![a.selector()]);
    a.exit().await;
}

// ── Bounds ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn more_candidates_than_the_bound_report_truncation_not_a_complete_list() {
    let (_tmp, base) = base();
    let a = Live::start(&base).await;
    for _ in 0..=MAX_CANDIDATES {
        let name = format!("s-{}", Incarnation::new().selector());
        std::fs::create_dir(base.join(name)).unwrap();
    }
    std::fs::create_dir(base.join("not-an-incarnation")).unwrap();
    let listing = list(&base).await;
    assert_eq!(listing.incomplete, vec![Incomplete::Truncated]);
    assert!(listing.rows.len() <= 1);
    a.exit().await;
}

#[tokio::test]
async fn an_unresponsive_candidate_times_out_alone_and_marks_the_listing_incomplete() {
    let (_tmp, base) = base();
    let silent = Arc::new(Incarnation::new());
    let (publication, listener) = Publication::create(&base, &silent).unwrap();
    publication
        .publish(&silent, std::process::id(), &test_scope())
        .unwrap();
    let hold = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            open.push(stream);
        }
    });
    let healthy = Live::start(&base).await;
    let started = Instant::now();
    let listing = list(&base).await;
    assert!(started.elapsed() < super::TOTAL_DEADLINE + Duration::from_secs(1));
    assert_eq!(selectors(&listing), vec![healthy.selector()]);
    assert_eq!(listing.incomplete, vec![Incomplete::TimedOut]);
    hold.abort();
    healthy.exit().await;
    drop(publication);
}

// ── Task 0b: captured discovery evidence ────────────────────────────────────

/// Captures real binary-to-binary Unix IPC for each discovery scenario, keeps
/// the revision/binding/scenario and a digest of the sanitized fixture or a
/// refusal receipt (zero application writes for pre-frame failures), and drives
/// the production decoder over the sanitized capture before asserting a shape.
/// The record is written to `/tmp/s271-discovery-evidence/discovery-evidence.json`.
#[tokio::test]
async fn discovery_evidence_is_captured_and_decodes_with_the_production_decoder() {
    use sha2::{Digest, Sha256};

    let (_tmp, base) = base();
    let a = Live::start(&base).await;
    let socket = a.socket();
    let mut scenarios = Vec::new();
    let digest = |bytes: &[u8]| hex::encode(Sha256::digest(bytes));

    // Authenticated listing, both states: capture the server's real reply frame.
    for (busy, expected) in [(false, "idle"), (true, "busy")] {
        a.set_busy(busy);
        let written = raw_exchange(&socket, &hello_bytes(VERSION, OP_STATUS)).await;
        let mut frame: &[u8] = &written;
        let body = wire::read_frame(&mut frame).await.expect("one whole frame");
        assert!(frame.is_empty(), "exactly one frame and nothing after it");
        let mut reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
        reply["selector"] = "<selector>".into();
        reply["sig"] = "<signature>".into();
        let sanitized = serde_json::to_vec(&reply).unwrap();
        // The production decoder, over the sanitized capture, before asserting shape.
        let decoded: StatusReply = serde_json::from_slice(&sanitized).expect("production decoder");
        assert_eq!((decoded.v, decoded.state.as_str()), (VERSION, expected));
        scenarios.push(serde_json::json!({
            "scenario": format!("authenticated status, session {expected}"),
            "outcome": "reply",
            "server_frames": 1,
            "sanitized_fixture_sha256": digest(&sanitized),
        }));
    }
    a.set_busy(false);

    // Pre-frame failures record the credentials outcome and zero application writes.
    let receipt = |scenario: &str, outcome: &str, written: &[u8]| {
        serde_json::json!({
            "scenario": scenario,
            "outcome": outcome,
            "application_bytes_written_by_server": written.len(),
            "refusal_receipt_sha256": digest(format!("{scenario}|{outcome}|{}", written.len()).as_bytes()),
        })
    };
    let wrong_version = raw_exchange(&socket, &hello_bytes(VERSION + 1, OP_STATUS)).await;
    assert!(wrong_version.is_empty());
    scenarios.push(receipt(
        "wrong protocol version",
        "closed unanswered",
        &wrong_version,
    ));
    let wrong_role = raw_exchange(&socket, &hello_bytes(VERSION, "send")).await;
    assert!(wrong_role.is_empty());
    scenarios.push(receipt(
        "wrong role or operation (read-only probe submits)",
        "closed unanswered",
        &wrong_role,
    ));

    let foreign = Live::start_with(
        &base,
        MeshConfig {
            expected_uid: fsx::euid().wrapping_add(1),
            ..MeshConfig::default()
        },
        std::process::id(),
    )
    .await;
    let foreign_written = raw_exchange(&foreign.socket(), &hello_bytes(VERSION, OP_STATUS)).await;
    assert!(foreign_written.is_empty());
    scenarios.push(receipt(
        "foreign kernel UID",
        "closed before any read or write",
        &foreign_written,
    ));
    foreign.exit().await;

    // Old incarnation: the withdrawn selector no longer lists and its endpoint is gone.
    let old = Live::start(&base).await;
    let old_selector = old.selector();
    let old_dir = old.dir.clone();
    old.exit().await;
    assert!(!selectors(&list(&base).await).contains(&old_selector));
    assert!(!old_dir.exists());
    scenarios.push(receipt(
        "old incarnation",
        "not listed; endpoint withdrawn",
        &[],
    ));

    // Changed endpoint: a descriptor pinned to a key that the listener does not hold.
    let genuine = Arc::new(Incarnation::new());
    let (publication, listener) = Publication::create(&base, &genuine).unwrap();
    let mut decoy = MeshListener::spawn_with(
        listener,
        MeshConfig::default(),
        Arc::new(genuine.impostor_of()),
        Arc::new(TurnFlag(AtomicBool::new(false))),
        None,
        Arc::new(publication.registry_root().expect("root")),
        Arc::new(Semaphore::new(MAX_MESH_HANDLERS)),
    );
    publication
        .publish(&genuine, std::process::id(), &test_scope())
        .unwrap();
    assert_eq!(selectors(&list(&base).await), vec![a.selector()]);
    scenarios.push(receipt(
        "changed endpoint (wrong pinned key)",
        "skipped; no row",
        &[],
    ));
    decoy.shutdown().await;
    drop(publication);

    // Disconnect: a client that leaves mid-handshake frees its handler.
    let stats = a.mesh.stats();
    drop(UnixStream::connect(&socket).await.unwrap());
    wait_until(|| stats.active() == 0).await;
    scenarios.push(receipt(
        "client disconnect mid-handshake",
        "handler released",
        &[],
    ));

    let record = serde_json::json!({
        "story": "27.1 task 1 (discovery)",
        "binding": "linux unix-domain socket, SO_PEERCRED, ed25519 status challenge v1",
        "revision": "nx/s271 working tree on int/feature",
        "mapped_two_uid_witness": "not run here: needs a user namespace; foreign-UID admission driven with a foreign expected UID",
        "scenarios": scenarios,
    });
    let dir = Path::new("/tmp/s271-discovery-evidence");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("discovery-evidence.json"),
        serde_json::to_vec_pretty(&record).unwrap(),
    )
    .unwrap();
    a.exit().await;
}

// ── Review fixes: reaper provenance, redirectable prefixes, connect errors ──

#[tokio::test]
async fn a_prefix_link_nobody_else_can_redirect_is_walked_but_a_redirectable_one_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    private_dir(&real);
    // Like `/var/run` -> `/run`: our own link in a directory only we can write.
    symlink("real", tmp.path().join("link")).unwrap();
    let through_link = tmp.path().join("link").join("rustain").join("sessions");
    let a = Live::start(&through_link).await;
    assert!(
        real.join("rustain").join("sessions").is_dir(),
        "created at the target"
    );
    assert_eq!(selectors(&list(&through_link).await), vec![a.selector()]);
    a.exit().await;

    // A link in a sticky world-writable directory can be replaced by another
    // account, so it is refused (and nothing is created through it).
    let shared = tmp.path().join("shared");
    private_dir(&shared);
    chmod(&shared, 0o1777);
    let elsewhere = tmp.path().join("elsewhere");
    private_dir(&elsewhere);
    symlink(&elsewhere, shared.join("redirect")).unwrap();
    let redirected = shared.join("redirect").join("rustain").join("sessions");
    assert!(listing_is_refused(&redirected).await);
    assert!(Publication::create(&redirected, &Incarnation::new()).is_err());
    assert!(std::fs::read_dir(&elsewhere).unwrap().next().is_none());

    // A target that climbs with `..` is never followed.
    symlink("../real", tmp.path().join("climb")).unwrap();
    let climbing = tmp.path().join("climb").join("rustain").join("sessions");
    assert!(listing_is_refused(&climbing).await);
}

#[tokio::test]
async fn the_reaper_leaves_an_entry_that_only_looks_like_a_stale_incarnation() {
    let (_tmp, base) = base();
    let live = Live::start(&base).await;
    let lookalike = base.join(format!("s-{}", Incarnation::new().selector()));
    std::fs::create_dir(&lookalike).unwrap();
    chmod(&lookalike, 0o700);
    // Unlocked, empty, private lock; plus unrelated files at the reserved names.
    let reserved = [
        ("lock", b"".as_slice()),
        ("token", b"this is somebody else's file".as_slice()),
        ("registration.json", b"{\"mine\":true}".as_slice()),
        ("mesh.sock", b"not a socket".as_slice()),
    ];
    for (name, body) in reserved {
        std::fs::write(lookalike.join(name), body).unwrap();
        chmod(&lookalike.join(name), 0o600);
    }
    let _next = Live::start(&base).await;
    for (name, body) in reserved {
        assert_eq!(
            std::fs::read(lookalike.join(name)).unwrap(),
            body,
            "{name} must survive a reap pass"
        );
    }
    assert_eq!(list(&base).await.rows.len(), 2);
    live.exit().await;
}

#[tokio::test]
async fn a_full_backlog_is_an_incomplete_listing_not_a_complete_empty_one() {
    let (_tmp, base) = base();
    let incarnation = Arc::new(Incarnation::new());
    let (publication, listener) = Publication::create(&base, &incarnation).unwrap();
    publication
        .publish(&incarnation, std::process::id(), &test_scope())
        .unwrap();
    // Never accepted: fill the listen backlog until connect reports it is full.
    let mut filler = Vec::new();
    let socket = base
        .join(format!("s-{}", incarnation.selector()))
        .join("mesh.sock");
    loop {
        match UnixStream::connect(&socket).await {
            Ok(stream) => filler.push(stream),
            Err(error) => {
                assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock, "{error:?}");
                break;
            }
        }
        assert!(filler.len() < 100_000, "the backlog never filled");
    }
    let listing = list(&base).await;
    assert!(listing.rows.is_empty());
    assert_eq!(listing.incomplete, vec![Incomplete::Refused], "{listing:?}");
    drop((filler, listener, publication));
}

// ── Slice 1b: ADR-27-1-01 Amendment 1, points 3, 6 and 7 ────────────────────

/// A UID this test does not run as, standing in for the kernel's overflow UID.
fn somebody_else() -> u32 {
    fsx::euid().wrapping_add(1)
}

#[tokio::test]
async fn the_overflow_uid_neither_publishes_nor_lists_and_an_ordinary_uid_does_both() {
    let (tmp, base) = base();
    let cancel = CancellationToken::new();
    let in_time = || tokio::time::Instant::now() + super::TOTAL_DEADLINE;

    // Nothing exists yet: the refusal is not an empty list, and creates nothing.
    let listed = lister::list_until(&base, None, &cancel, in_time(), fsx::euid()).await;
    assert!(
        listed
            .expect_err("refused")
            .to_string()
            .contains("unmapped")
    );
    assert!(Publication::create_as(&base, &Incarnation::new(), fsx::euid()).is_err());
    assert!(!tmp.path().join("rustain").exists());

    // Control: the same calls under an ordinary UID.
    let incarnation = Incarnation::new();
    let created = Publication::create_as(&base, &incarnation, somebody_else());
    assert!(created.is_ok());
    drop(created);
    let live = Live::start(&base).await;
    let listing = lister::list_until(&base, None, &cancel, in_time(), somebody_else())
        .await
        .unwrap();
    assert_eq!(selectors(&listing), vec![live.selector()]);
    // Strangers shown as root would pass the ancestor rule: refused for everyone.
    assert!(
        lister::list_until(&base, None, &cancel, in_time(), 0)
            .await
            .is_err()
    );
    assert!(Publication::create_as(&base, &Incarnation::new(), 0).is_err());
    // A live session does not turn the refusal into a row either.
    assert!(
        lister::list_until(&base, None, &cancel, in_time(), fsx::euid())
            .await
            .is_err()
    );
    live.exit().await;
}

#[test]
fn an_unreadable_overflow_setting_means_the_kernel_default() {
    assert_eq!(fsx::overflow_uid_from(Some("12345\n".to_owned())), 12345);
    for setting in [None, Some(String::new()), Some("nobody".to_owned())] {
        assert_eq!(fsx::overflow_uid_from(setting), 65534);
    }
}

#[tokio::test]
async fn a_deadline_spent_before_the_first_probe_is_an_incomplete_listing() {
    let (_tmp, base) = base();
    let live = Live::start(&base).await;
    let cancel = CancellationToken::new();
    let spent = tokio::time::Instant::now();
    let listing = lister::list_until(&base, None, &cancel, spent, somebody_else())
        .await
        .unwrap();
    assert!(listing.rows.is_empty(), "no probe was started: {listing:?}");
    assert_eq!(listing.incomplete, vec![Incomplete::Deadline]);

    // Control: the same registry lists completely with time left.
    let listing = list(&base).await;
    assert_eq!(selectors(&listing), vec![live.selector()]);
    assert!(listing.is_complete());

    live.exit().await;

    // Neither an empty registry nor an absent one is an empty success then.
    let absent = base.with_file_name("elsewhere");
    for base in [&base, &absent] {
        let listing = lister::list_until(base, None, &cancel, spent, somebody_else())
            .await
            .unwrap();
        assert_eq!(listing.incomplete, vec![Incomplete::Deadline], "{base:?}");
        assert!(list(base).await.is_complete(), "control: {base:?}");
    }
}

#[tokio::test]
async fn a_refusal_names_the_supplied_component_and_never_a_registry_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let refusal = async |base: &Path| {
        let listed = lister::list(base, None, &cancel)
            .await
            .expect_err("listing is refused");
        let Err(published) = Publication::create(base, &Incarnation::new()) else {
            panic!("publishing is refused");
        };
        assert_eq!(listed, published, "both refuse for the same reason");
        listed
    };

    // The group-writable ancestor is named, not its parent or its child.
    let team = tmp.path().join("team");
    let base = team.join("run").join("rustain").join("sessions");
    private_dir(&base);
    chmod(&team, 0o770);
    let said = refusal(&base).await.to_string();
    assert!(said.starts_with(&format!("{team:?}: ")), "{said}");
    assert!(said.contains("XDG_RUNTIME_DIR"), "names a remedy: {said}");
    chmod(&team, 0o700);

    // Behind a link, the operator's own component is named, not the target.
    let hidden = tmp.path().join("hidden-target");
    private_dir(&hidden);
    chmod(&hidden, 0o770);
    let link = tmp.path().join("link");
    symlink("hidden-target", &link).unwrap();
    let said = refusal(&link.join("rustain").join("sessions"))
        .await
        .to_string();
    assert!(said.starts_with(&format!("{link:?} ")), "{said}");
    assert!(!said.contains("hidden-target"), "{said}");

    // A refused registry holding hostile names: its own path, and none of them.
    std::fs::create_dir(base.join("s-\u{1b}[31mhostile")).unwrap();
    std::fs::create_dir(base.join(format!("s-{}", "ab".repeat(16)))).unwrap();
    chmod(&base, 0o750);
    let refused = refusal(&base).await;
    let said = refused.to_string();
    assert!(said.starts_with(&format!("{base:?}: ")), "{said}");
    assert!(said.contains("0700"), "names a remedy: {said}");
    assert!(
        !said.contains("hostile") && !said.contains("abab"),
        "{said}"
    );

    // Control characters in the operator's own path reach no terminal raw.
    let odd = tmp.path().join("odd\u{1b}[31m");
    private_dir(&odd);
    chmod(&odd, 0o777);
    let said = refusal(&odd.join("rustain").join("sessions"))
        .await
        .to_string();
    assert!(!said.contains('\u{1b}'), "{said:?}");

    // The model's tool gives the reason and no path at all.
    use super::tool::SessionTools;
    use crate::domain::ports::ToolSetPort;
    let tools = SessionTools::wrap(
        Arc::new(crate::adapters::noop::NoOpToolSet),
        super::SessionsBinding {
            base: base.clone(),
            selector: super::OwnSelector::new(Incarnation::new().selector()),
            send: super::send_tool::SendSlot::default(),
        },
    );
    let result = tools
        .execute(
            crate::domain::models::LIST_SESSIONS_TOOL_NAME,
            serde_json::json!({}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(result.is_error);
    assert!(
        result.content.contains(refused.reason.0) && !result.content.contains('/'),
        "{}",
        result.content
    );
}
