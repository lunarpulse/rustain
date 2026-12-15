//! Effect shell for `/artifacts`, `/artifact` and `Ctrl+X, E` (Story 18.3a-c,
//! AC3 / AC4 / AC5).
//!
//! A sibling of `room_bridge` for the same two reasons that module exists: keep
//! `event_loop.rs` inside its line budget, and keep `adapters/tui/handlers/`
//! free of `crate::infrastructure::*` imports. The handler parses and renders;
//! this performs the I/O.
//!
//! # The write authority is the journal, not a process
//!
//! `/artifact review` appends through [`PatchReviewRecorder`] — the narrow
//! domain port whose sole implementation wraps `PatchMergeBack::review`. That
//! is **durable-first, bus-second**: a journal failure returns `Err` and
//! nothing reaches the bus.
//!
//! `/artifact apply` is deliberately separate from the verdict port: after
//! confirmation this bridge reaches one [`PatchApplyExecutor`] domain port.
//! The bridge contains no direct `git apply` and mints no apply events.
//!
//! # Addressing goes through the projection
//!
//! Ruling P3. `PatchMergeBack::review` validates against the artifact *store*
//! only, and the room's `PatchReviewed` fold silently no-ops for an artifact it
//! has never seen — so a raw-id front door lets a verdict be journaled and then
//! vanish. Every id typed by the operator is resolved against
//! `room.artifacts()` and the **resolved** `ArtifactRef` is what reaches the
//! port.

use crate::adapters::tui::decision_queue::{self, ArtifactCardMode, PendingArtifactCard};
use crate::adapters::tui::handlers::artifact_command::{
    self as handler, ArtifactCommandArgs, ResolveError,
};
use crate::adapters::tui::presentation::reducer;
use crate::adapters::tui::state::TuiState;
use crate::domain::models::{
    AgentId, ArtifactRef, OperatorApplyFinding, OrchestrationRoom, PermissionMode, ReviewVerdict,
    RoomEditDecision, RoomEditKind, RoomEvent,
};
use crate::domain::ports::{
    PatchApplyExecutor, PatchApplyResolver, PatchReviewError, PatchReviewRecorder,
    RoomJournalReader,
};
use crate::domain::services::patch_review::{MergeBackPolicy, PatchDisposition};
use crate::domain::services::room_role::{local_room_role, room_edit_decision};
use crate::infrastructure::runtime::app_state::AppState;

/// Message shown when the workspace has no orchestration journal at all.
const NO_JOURNAL: &str =
    "this session has no orchestration journal (the subagent subsystem is not composed)";

/// Message shown when the journal exists but no verdict recorder is composed.
const NO_RECORDER: &str =
    "this session composed no merge-back service, so no verdict can be recorded";

/// The principal acting on `/artifact review`, `/artifact apply` and
/// `/artifact resolve`.
///
/// 🔴 **This is a SEAM, not enforcement, and saying so is load bearing (ruling
/// P2).** The function returns [`AgentId::local_operator`] unconditionally, so
/// [`local_room_role`] always answers `Owner` and
/// [`room_edit_decision`] is a **constant function** in this build. It ships
/// anyway, for the reason 18.3a shipped the identical `RoleAssignment` call:
/// it is the seam 18.4's role-parameterised projection needs, and adding it now
/// costs one line where finding every durable-write path later costs a survey.
///
/// ⛔ **Do not describe this as enforcement anywhere.** No behavioural test can
/// show a `Viewer` being refused on the production path, because no `Viewer`
/// principal can be constructed here; such a test would be a Rule-0 vacuous
/// keystone. The evidence is the structural routing ratchet in
/// `tests/conformance_18_3a_c_artifacts.rs`, plus a domain unit test that
/// drives the pure `room_edit_decision(Viewer, DurableContent)` case and is
/// labelled as covering the **core**, not the production path.
///
/// ⚠ **It is a CONSTANT, and 18.3a-f made that constant load bearing.** Every
/// operator-attributed durable record now flows from here — the write-ahead
/// apply record's `applier` field (18.3a-e) and the operator inspection
/// record's `inspector` field (18.3a-f) — so each has exactly one possible
/// value, and two humans at one workstation are one identity in the journal.
/// That is honest only while nothing words it otherwise: both fields are
/// **attribution, never accountability** (UX-DR-ROOM-04).
///
/// ⚠ Those two records are named by *description* rather than by symbol on
/// purpose. `conformance_18_3a_d_apply.rs` forbids the apply-event symbols
/// anywhere in this file with a bare substring scan — the bridge must not mint
/// apply events, and the ratchet does not distinguish prose from code. ⛔ Do
/// not add an intra-doc link here to "fix" the readability; the ratchet is
/// right and this comment is the cheaper side to bend.
///
/// The trigger is named rather than implied: **`DF-18-3a-f-OPERATOR-SINGULARITY`**
/// fires when a second constructible operator identity exists (a login, a
/// session-scoped principal, or a peer admitted as a room `Editor` in 18.4) —
/// ⛔ not merely when someone wants better attribution. An unnamed trigger
/// sitting in code on a load-bearing field is the `DF-18-3a-b-ASSIGN-MINT` /
/// `DF-18-3a-ROLE-PROJECTION` failure verbatim. ⛔ Do not add a per-user field
/// ahead of the principal.
fn acting_principal() -> AgentId {
    AgentId::local_operator()
}

/// One-call shell for the `/artifacts` dispatch arm.
///
/// `pub` so the Rust front-door keystone drives this callee with a real
/// `AppState`. Native `test_story_19_21e_panel_paths.py` controls also drive the
/// root slash/chord dispatch and populated Sidebar/Dashboard rendering.
pub async fn artifacts_command(
    state: &mut TuiState,
    conversation_id: &str,
    cmd_arg: Option<&str>,
    app_state: &AppState,
    permission_mode: PermissionMode,
) {
    dispatch(
        state,
        conversation_id,
        true,
        cmd_arg,
        app_state,
        permission_mode,
    )
    .await;
}

/// One-call shell for the `/artifact` dispatch arm. `pub` for the same
/// front-door keystone reason as [`artifacts_command`].
pub async fn artifact_command(
    state: &mut TuiState,
    conversation_id: &str,
    cmd_arg: Option<&str>,
    app_state: &AppState,
    permission_mode: PermissionMode,
) {
    dispatch(
        state,
        conversation_id,
        false,
        cmd_arg,
        app_state,
        permission_mode,
    )
    .await;
}

async fn dispatch(
    state: &mut TuiState,
    conversation_id: &str,
    bare_list: bool,
    cmd_arg: Option<&str>,
    app_state: &AppState,
    permission_mode: PermissionMode,
) {
    let command = match handler::parse_artifact_command(bare_list, cmd_arg) {
        Ok(command) => command,
        Err(message) => return warn(state, conversation_id, app_state, message),
    };
    match command {
        ArtifactCommandArgs::List => {
            open_artifacts_view(app_state, state, permission_mode).await;
        }
        ArtifactCommandArgs::Show { id } => {
            open_window(app_state, state, conversation_id, &id, permission_mode).await;
        }
        ArtifactCommandArgs::Apply { id } => {
            if let Err(message) =
                open_apply_card(app_state, state, conversation_id, &id, permission_mode).await
            {
                warn(state, conversation_id, app_state, message);
            }
        }
        ArtifactCommandArgs::Review { id, verdict } => {
            match review_artifact(app_state, &id, verdict, permission_mode).await {
                Ok((message, _event)) => {
                    confirm(state, message);
                    // ⛔ NO bus emit here. `PatchMergeBack::persist` already
                    // emitted the journaled `PatchReviewed` — durable-first,
                    // bus-second — so re-emitting the returned event puts TWO
                    // copies of every verdict on the bus: daemon, wire-log and
                    // transcript subscribers would each see the review twice.
                    // `_event` is returned as evidence of what was appended,
                    // for the round-trip keystone, not for re-emission.
                    // Refold so the row's decision moves on the next paint
                    // without waiting for a reopen.
                    refresh_panel(app_state, state, permission_mode).await;
                }
                Err(message) => warn(state, conversation_id, app_state, message),
            }
        }
        ArtifactCommandArgs::Resolve { id, finding } => {
            if let Err(message) =
                open_resolve_card(app_state, state, conversation_id, &id, finding).await
            {
                warn(state, conversation_id, app_state, message);
            }
        }
    }
}

/// Open the Artifacts tab (`/artifacts`): the hub opens at once, then the one durable read
/// folds the journal for THIS host.
async fn open_artifacts_view(
    app_state: &AppState,
    state: &mut TuiState,
    permission_mode: PermissionMode,
) {
    reducer::open_mission_control(
        state,
        crate::adapters::tui::mission_control::McTab::Artifacts,
    );
    refresh_panel(app_state, state, permission_mode).await;
}

fn warn(state: &mut TuiState, conversation_id: &str, app_state: &AppState, message: String) {
    state.needs_redraw = true;
    let _ = app_state
        .event_bus
        .emit_domain(crate::domain::events::AppEvent::SystemNotice {
            conversation_id: Some(conversation_id.to_owned()),
            level: crate::domain::models::NoticeLevel::Warning,
            message,
        });
}

/// A result the operator asked for (a recorded verdict, an apply outcome): a success notice
/// that the Notification Log keeps. The class-V transcript row it used to be is gone (21-7).
fn confirm(state: &mut TuiState, message: String) {
    crate::adapters::tui::notifications::success(
        state,
        crate::adapters::tui::notifications::NoticeSource::System,
        message,
    );
}

/// Refresh the fold from the durable journal and hand the Artifacts tab its rows.
///
/// **Never live.** One consistent read under a shared `flock`; the tab says "as of <time>"
/// and takes no head poll (`DF-18-3a-c-ARTIFACT-HEAD-POLL`).
pub(crate) async fn refresh_panel(
    app_state: &AppState,
    state: &mut TuiState,
    permission_mode: PermissionMode,
) {
    read_fold(app_state, state, permission_mode).await;
    publish_rows(state);
}

/// The tab shows exactly what the fold says now (selection by id survives the replacement).
pub fn publish_rows(state: &mut TuiState) {
    let list = crate::adapters::tui::mission_control::artifacts::list(&state.artifacts_panel);
    state.mission_control.set_list(
        crate::adapters::tui::mission_control::McTab::Artifacts,
        list.rows,
        list.empty,
        list.note,
    );
    state.needs_redraw = true;
}

async fn read_fold(app_state: &AppState, state: &mut TuiState, permission_mode: PermissionMode) {
    let workspace = &app_state.compose_snapshot.workspace_path;
    let host_id = crate::infrastructure::subagent::current_host_id(workspace);
    let policy = effective_policy(app_state);
    let Some(reader) = journal_reader(app_state) else {
        state.artifacts_panel.not_attached = true;
        state.artifacts_panel.error = None;
        state.artifacts_panel.host_id = host_id;
        return;
    };
    let entries = match reader.load_entries().await {
        Ok(entries) => entries,
        Err(error) => {
            state.artifacts_panel.error = Some(error.to_string());
            return;
        }
    };
    let (room, max_seq, unknown_records) =
        fold_artifacts_read(entries, room_id(workspace), &host_id);
    let now = chrono::Utc::now().timestamp_millis();
    state.artifacts_panel.apply_read(
        room,
        host_id,
        max_seq,
        unknown_records,
        now,
        policy,
        permission_mode,
    );
}

/// Fold one durable read into the panel's inputs: the host-honest room, the
/// high-water sequence, and the count of records this build cannot recognise.
///
/// `pub` so a keystone can enter here — this is the nearest test-visible seam
/// that is still **on** the production path ([`refresh_panel`] is its only
/// production caller), not a bypass beneath it.
#[must_use]
pub fn fold_artifacts_read(
    entries: Vec<crate::domain::models::JournalEntry>,
    room_id: crate::domain::models::OrchestrationRoomId,
    host_id: &str,
) -> (OrchestrationRoom, u64, usize) {
    let max_seq = entries.last().map(|entry| entry.seq).unwrap_or(0);
    let mut unknown_records = 0usize;
    let events: Vec<RoomEvent> = entries
        .into_iter()
        .filter_map(|entry| match entry.record {
            // Private custody handles are never generic artifact addresses.
            crate::domain::models::JournalRecord::Room(
                RoomEvent::VisitTurnRecorded { .. }
                | RoomEvent::VisitLinked { .. }
                | RoomEvent::LocalEngagement { .. }
                | RoomEvent::ObligationUncertain { .. },
            ) => None,
            crate::domain::models::JournalRecord::Room(event) => {
                if event == RoomEvent::Unrecognized {
                    unknown_records += 1;
                }
                Some(event)
            }
            _ => None,
        })
        .collect();
    // `project_for_host`, never bare `project()`: the host-bound derivation is
    // what keeps a foreign-host artifact honest about where it lives.
    let room = OrchestrationRoom::project_for_host(room_id, events, host_id);
    (room, max_seq, unknown_records)
}

fn room_id(workspace: &std::path::Path) -> crate::domain::models::OrchestrationRoomId {
    crate::domain::models::OrchestrationRoomId::parse(format!(
        "room-{}",
        crate::infrastructure::paths::workspace_hash(workspace)
    ))
    .expect("workspace hash produces a valid room id")
}

/// The read side of the one journal, or `None` when none is composed.
fn journal_reader(app_state: &AppState) -> Option<std::sync::Arc<dyn RoomJournalReader>> {
    app_state.transparency.as_ref()?;
    Some(std::sync::Arc::new(
        crate::infrastructure::subagent::node_journal::WorkspaceJournalReader::open_workspace(
            &app_state.compose_snapshot.workspace_path,
        ),
    ))
}

/// The merge-back policy the apply path uses, or the fail-closed default when
/// no merge-back service is composed (in which case there are no patches to
/// describe either).
fn effective_policy(app_state: &AppState) -> MergeBackPolicy {
    app_state
        .patch_review
        .as_ref()
        .map(|recorder| recorder.effective_policy())
        .unwrap_or_default()
}

async fn load_room(app_state: &AppState) -> Result<OrchestrationRoom, String> {
    let workspace = &app_state.compose_snapshot.workspace_path;
    let host_id = crate::infrastructure::subagent::current_host_id(workspace);
    let reader = journal_reader(app_state).ok_or_else(|| NO_JOURNAL.to_owned())?;
    let entries = reader.load_entries().await.map_err(|e| e.to_string())?;
    Ok(fold_artifacts_read(entries, room_id(workspace), &host_id).0)
}

/// Open the artifact window for `typed` (an id prefix or a full id): resolve it against the
/// room fold, read its stored body and open the one window frame. The facts are the
/// drill-down's; an unreadable body is said in the window, never faked. An id the fold does
/// not know is today's refusal text as a Warning.
pub async fn open_window(
    app_state: &AppState,
    state: &mut TuiState,
    conversation_id: &str,
    typed: &str,
    permission_mode: PermissionMode,
) {
    match build_window(app_state, typed, permission_mode).await {
        Ok((window, title)) => {
            reducer::open_artifact_window(state, window, title);
        }
        // The Warning is addressed to the conversation that asked: the runtime drops a notice
        // addressed to none.
        Err(message) => warn(state, conversation_id, app_state, message),
    }
}

async fn build_window(
    app_state: &AppState,
    typed: &str,
    permission_mode: PermissionMode,
) -> Result<
    (
        crate::adapters::tui::artifact_window::ArtifactWindowState,
        String,
    ),
    String,
> {
    use crate::adapters::tui::artifact_window::{ArtifactBody, ArtifactWindowState};
    let room = load_room(app_state).await?;
    let artifact = handler::resolve_artifact(&room, typed).map_err(|e| e.to_string())?;
    let policy = effective_policy(app_state);
    let body = match app_state.patch_review.as_ref() {
        Some(recorder) => recorder
            .body(&artifact.id)
            .await
            .map(ArtifactBody::Source)
            .unwrap_or_else(|error| ArtifactBody::Unavailable(error.to_string())),
        None => ArtifactBody::Unavailable(NO_RECORDER.to_owned()),
    };
    let facts = handler::render_facts(artifact, &room, permission_mode, &policy);
    Ok((
        ArtifactWindowState::new(artifact.id.as_str().to_owned(), facts, body),
        crate::adapters::tui::mission_control::artifacts::window_title(artifact),
    ))
}

async fn open_apply_card(
    app_state: &AppState,
    state: &mut TuiState,
    conversation_id: &str,
    typed: &str,
    permission_mode: PermissionMode,
) -> Result<(), String> {
    if decision_queue::artifact_pending(state, conversation_id) {
        return Err("an artifact apply decision is already awaiting your answer".to_owned());
    }
    let room = load_room(app_state).await?;
    let artifact = handler::resolve_artifact(&room, typed)
        .map_err(|error| error.to_string())?
        .clone();
    let policy = effective_policy(app_state);
    let decision = crate::domain::services::patch_review::operator_patch_decision(
        &artifact,
        permission_mode,
        &policy,
    )
    .ok_or_else(|| "only patch artifacts can be applied".to_owned())?;
    match decision.disposition {
        PatchDisposition::Applies => {}
        PatchDisposition::AutoApplies => {
            return Err(auto_applies_refusal(&room, &artifact.id));
        }
        refused => return Err(handler::disposition_sentence(refused)),
    }
    if app_state.patch_apply.is_none() {
        return Err(
            "this session composed no merge-back service, so no patch can be applied".to_owned(),
        );
    }
    let recorder = app_state
        .patch_review
        .as_ref()
        .ok_or_else(|| NO_RECORDER.to_owned())?;
    let body = recorder
        .body(&artifact.id)
        .await
        .map_err(|error| error.to_string())?;
    let files = patch_files(&body);
    let predates_apply_records = room.predates_apply_records().contains(&artifact.id);
    decision_queue::raise_artifact(
        state,
        PendingArtifactCard {
            conversation_id: conversation_id.to_owned(),
            artifact,
            files,
            workspace: app_state.compose_snapshot.workspace_path.clone(),
            predates_apply_records,
            mode: ArtifactCardMode::Apply,
        },
    );
    state.needs_redraw = true;
    Ok(())
}

/// Open the confirmation card for `/artifact resolve <id> present|absent`
/// (Story 18.3a-f).
///
/// ⛔ **No disposition pre-gate here, and that is deliberate.** The apply door
/// refuses anything that is not `PatchDisposition::Applies`, because it is
/// about to write. This verb writes nothing to the workspace, and a wedged
/// artifact is *precisely* one whose review disposition no longer matters — the
/// operator is reporting on a mutation that may already have happened. The one
/// gate that governs it is the wedged-only check, and it lives behind the port,
/// under both locks, re-read after they are held. Deciding it here as well
/// would be a second derivation racing the authoritative one.
async fn open_resolve_card(
    app_state: &AppState,
    state: &mut TuiState,
    conversation_id: &str,
    typed: &str,
    finding: crate::domain::models::OperatorApplyFinding,
) -> Result<(), String> {
    if decision_queue::artifact_pending(state, conversation_id) {
        return Err("an artifact decision is already awaiting your answer".to_owned());
    }
    let room = load_room(app_state).await?;
    // Projection-authoritative addressing (`ADR-18-3a-c-01` D4): unknown,
    // ambiguous-with-candidates and in-store-but-not-in-fold all refuse here,
    // for free, rather than journaling a record that then vanishes.
    let artifact = handler::resolve_artifact(&room, typed)
        .map_err(|error| error.to_string())?
        .clone();
    if artifact.kind != crate::domain::models::ArtifactKind::Patch {
        return Err("only patch artifacts have an apply state to resolve".to_owned());
    }
    if app_state.patch_resolve.is_none() {
        return Err(
            "this session composed no merge-back service, so no apply can be resolved".to_owned(),
        );
    }
    let recorder = app_state
        .patch_review
        .as_ref()
        .ok_or_else(|| NO_RECORDER.to_owned())?;
    let body = recorder
        .body(&artifact.id)
        .await
        .map_err(|error| error.to_string())?;
    let files = patch_files(&body);
    let predates_apply_records = room.predates_apply_records().contains(&artifact.id);
    decision_queue::raise_artifact(
        state,
        PendingArtifactCard {
            conversation_id: conversation_id.to_owned(),
            artifact,
            files,
            workspace: app_state.compose_snapshot.workspace_path.clone(),
            predates_apply_records,
            mode: ArtifactCardMode::Resolve(finding),
        },
    );
    state.needs_redraw = true;
    Ok(())
}

fn patch_files(body: &[u8]) -> Vec<String> {
    let Ok(text) = std::str::from_utf8(body) else {
        return vec!["paths unavailable".to_owned()];
    };
    let mut files = std::collections::BTreeSet::new();
    for rest in text
        .lines()
        .filter_map(|line| line.strip_prefix("diff --git "))
    {
        for path in diff_header_paths(rest) {
            files.insert(path);
        }
    }
    if files.is_empty() {
        files.insert("paths unavailable".to_owned());
    }
    files.into_iter().collect()
}

/// Source (`a/`) and destination (`b/`) paths from the text following
/// `diff --git `. Both sides are returned so a rename lists the removed path
/// alongside the added one. Git's C-style quoted header (`"a/…" "b/…"`, used
/// when a path contains a space, tab, or other quoting byte) is decoded;
/// unquoted headers split on ` b/`, which git never emits inside an unquoted
/// path. The confirmation card names every file the write mutates.
fn diff_header_paths(rest: &str) -> Vec<String> {
    if rest.starts_with('"') {
        let mut out = Vec::new();
        let mut cursor = rest;
        while let Some(open) = cursor.find('"') {
            let after_open = &cursor[open + 1..];
            let Some(close) = after_open.find('"') else {
                break;
            };
            let token = &after_open[..close];
            if let Some(p) = token
                .strip_prefix("a/")
                .or_else(|| token.strip_prefix("b/"))
            {
                out.push(p.to_owned());
            }
            cursor = after_open[close + 1..].trim_start();
        }
        return out;
    }
    let Some((src, dst)) = rest.split_once(" b/") else {
        return Vec::new();
    };
    let src = src.strip_prefix("a/").unwrap_or(src).trim_matches('"');
    [src, dst.trim_matches('"')]
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// Honest refusal for an `AutoApplies` patch at the operator door. The patch is
/// policy-auto-apply (not an operator-apply path), so the door always refuses —
/// but the message must not claim a workspace write the durable record does not
/// back. Only a recorded `Applied` outcome "already ran"; anything else is told
/// honestly that the auto path has not recorded a completed apply.
///
/// 🔴 **Deliberate per variant, not a silent default** (Story 18.3a-f, ruling
/// A1). This was a `matches!` equality against `Resolved(Applied)`, which meant
/// a new [`ApplyState`] variant read silently as *"not applied"* — the compiler
/// said nothing. An operator-reported `Present` is neither *"already ran"* (no
/// machine outcome is on record) nor plain *"nothing recorded"* (a human
/// inspected the tree and said the delta is there), so it gets its own
/// sentence. The trailing `_ =>` deliberately groups the remaining
/// no-completed-apply states (`NeverAttempted`, `Indeterminate`, the
/// non-`Applied` outcomes, and absent/unreadable operator reports) under one
/// honest message; ⛔ do not fold `Present` back into it. A future variant that
/// needs its own wording gets an explicit arm here — that is the audit A1 asks
/// for, not a compiler-enforced wildcard removal.
fn auto_applies_refusal(
    room: &OrchestrationRoom,
    artifact_id: &crate::domain::models::ArtifactId,
) -> String {
    use crate::domain::models::orchestration_room::{
        ApplyOutcome, ApplyState, OperatorApplyFinding,
    };
    match room.apply_state().get(artifact_id).copied() {
        Some(ApplyState::Resolved(ApplyOutcome::Applied)) => {
            "this patch auto-applies under policy and already ran at fan-out completion".to_owned()
        }
        Some(ApplyState::OperatorResolved(OperatorApplyFinding::Present)) => {
            "this patch auto-applies under policy; no completed apply is recorded, but an \
             operator reported its changes are already in the working tree"
                .to_owned()
        }
        _ => "this patch is set to auto-apply under policy; no completed apply is recorded yet"
            .to_owned(),
    }
}

/// Execute a confirmed apply through the room-edit gate and one domain port.
pub async fn apply_artifact(
    room: &OrchestrationRoom,
    executor: &dyn PatchApplyExecutor,
    acting: &AgentId,
    typed: &str,
    permission_mode: PermissionMode,
    policy: MergeBackPolicy,
) -> Result<String, String> {
    let artifact = handler::resolve_artifact(room, typed).map_err(|error| error.to_string())?;
    let decision = crate::domain::services::patch_review::operator_patch_decision(
        artifact,
        permission_mode,
        &policy,
    )
    .ok_or_else(|| "only patch artifacts can be applied".to_owned())?;
    match decision.disposition {
        PatchDisposition::Applies => {}
        PatchDisposition::AutoApplies => {
            return Err(auto_applies_refusal(room, &artifact.id));
        }
        refused => return Err(handler::disposition_sentence(refused)),
    }
    if room_edit_decision(local_room_role(acting), RoomEditKind::DurableContent)
        != RoomEditDecision::Allow
    {
        return Err(format!(
            "{} may not make durable room-content edits",
            acting.as_str()
        ));
    }
    let id = artifact.id.clone();
    let result = executor
        .apply_patch(
            artifact.clone(),
            decision.ownership,
            permission_mode,
            policy,
            Some(acting.clone()),
        )
        .await;
    Ok(handler::render_apply_result(&id, result))
}

/// Execute a confirmed operator report through the room-edit gate and the
/// **sibling** resolution port (Story 18.3a-f).
///
/// ⛔ Reaches [`PatchApplyResolver`], never [`PatchApplyExecutor`]: this call
/// performs no workspace write, and routing it through the apply port would
/// make that untrue by construction. `pub` so a keystone can enter here — the
/// nearest test-visible seam still ON the production path
/// ([`resolve_confirmed_card`] is its only production caller), not a bypass
/// beneath it. ⛔ The forbidden bypass is calling `PatchMergeBack` directly.
pub async fn resolve_artifact_apply(
    room: &OrchestrationRoom,
    resolver: &dyn PatchApplyResolver,
    acting: &AgentId,
    typed: &str,
    finding: OperatorApplyFinding,
) -> Result<String, String> {
    let artifact = handler::resolve_artifact(room, typed).map_err(|error| error.to_string())?;
    // The same room-content seam every durable write in this module passes
    // through. A constant function in this build (see `acting_principal`); the
    // structural routing ratchet, not a behavioural test, is its evidence.
    if room_edit_decision(local_room_role(acting), RoomEditKind::DurableContent)
        != RoomEditDecision::Allow
    {
        return Err(format!(
            "{} may not make durable room-content edits",
            acting.as_str()
        ));
    }
    let id = artifact.id.clone();
    let result = resolver
        .record_operator_inspection(artifact.clone(), finding, acting.clone())
        .await;
    Ok(handler::render_resolve_result(&id, finding, result))
}

/// Effect arm for an accepted card. The room is re-folded after the answer so
/// addressing and the gate never rely on the preview snapshot.
///
/// ⚑ **One effect arm, two modes** (ruling A7). The event loop calls this and
/// nothing else; the mode branch lives here, in a file with no size ratchet,
/// rather than as a second `InputAction` and a second render branch in
/// `event_loop.rs`.
pub async fn apply_confirmed_card(
    state: &mut TuiState,
    app_state: &AppState,
    card: PendingArtifactCard,
    permission_mode: PermissionMode,
) {
    let result = match card.mode {
        ArtifactCardMode::Apply => confirmed_apply(app_state, &card, permission_mode).await,
        ArtifactCardMode::Resolve(finding) => confirmed_resolve(app_state, &card, finding).await,
    };
    match result {
        Ok(message) => confirm(state, message),
        Err(message) => warn(state, &card.conversation_id, app_state, message),
    }
    refresh_panel(app_state, state, permission_mode).await;
}

async fn confirmed_apply(
    app_state: &AppState,
    card: &PendingArtifactCard,
    permission_mode: PermissionMode,
) -> Result<String, String> {
    let typed = card.artifact.id.as_str();
    match (load_room(app_state).await, app_state.patch_apply.as_ref()) {
        (Ok(room), Some(executor)) => {
            apply_artifact(
                &room,
                executor.as_ref(),
                &acting_principal(),
                typed,
                permission_mode,
                effective_policy(app_state),
            )
            .await
        }
        (Err(error), _) => Err(error),
        (_, None) => Err("this session composed no merge-back service".to_owned()),
    }
}

/// The production caller of [`PatchApplyResolver`] (Rule 1).
async fn confirmed_resolve(
    app_state: &AppState,
    card: &PendingArtifactCard,
    finding: OperatorApplyFinding,
) -> Result<String, String> {
    let typed = card.artifact.id.as_str();
    match (load_room(app_state).await, app_state.patch_resolve.as_ref()) {
        (Ok(room), Some(resolver)) => {
            resolve_artifact_apply(
                &room,
                resolver.as_ref(),
                &acting_principal(),
                typed,
                finding,
            )
            .await
        }
        (Err(error), _) => Err(error),
        (_, None) => Err("this session composed no merge-back service".to_owned()),
    }
}

/// Record one operator verdict durably.
///
/// Takes the [`AppState`] shell above it and its collaborators below, mirroring
/// `room_bridge::persist_room_role`: [`record_verdict`] is the seam the
/// round-trip keystone enters, and it is on the production path.
async fn review_artifact(
    app_state: &AppState,
    typed: &str,
    verdict: ReviewVerdict,
    permission_mode: PermissionMode,
) -> Result<(String, Option<RoomEvent>), String> {
    let room = load_room(app_state).await?;
    let recorder = app_state
        .patch_review
        .as_ref()
        .ok_or_else(|| NO_RECORDER.to_owned())?;
    record_verdict(
        &room,
        recorder.as_ref(),
        &acting_principal(),
        typed,
        verdict,
        permission_mode,
    )
    .await
}

/// The gated durable write, and the **first production caller** of
/// [`RoomEditKind::DurableContent`] in the codebase's history.
///
/// Returns the operator message plus the event that was actually appended.
/// The event is **evidence, not a re-emission source**: `PatchMergeBack::persist`
/// already emitted it to the bus after the journal accepted it (durable-first,
/// bus-second), and a caller that emits it again double-counts every verdict
/// for every bus subscriber.
///
/// `pub` so a keystone can enter here — this is the nearest test-visible seam
/// that is still **on** the production path ([`review_artifact`] is its only
/// production caller), not a bypass beneath it. ⛔ The forbidden bypass is
/// calling `PatchMergeBack::review` directly: that proves the service works,
/// not that the operator can reach it.
pub async fn record_verdict(
    room: &OrchestrationRoom,
    recorder: &dyn PatchReviewRecorder,
    acting: &AgentId,
    typed: &str,
    verdict: ReviewVerdict,
    _permission_mode: PermissionMode,
) -> Result<(String, Option<RoomEvent>), String> {
    // Ruling P3: resolve against the ROOM, never build an id from operator
    // text. `Unknown` covers both "no such artifact" and the silent-no-op case
    // where the artifact is in the store but absent from this room's fold.
    let artifact: &ArtifactRef = match handler::resolve_artifact(room, typed) {
        Ok(artifact) => artifact,
        Err(error @ (ResolveError::Unknown(_) | ResolveError::Ambiguous { .. })) => {
            return Err(error.to_string());
        }
    };

    // Ruling P2 — the room-content seam. A constant function in this build; the
    // structural ratchet, not a behavioural test, is its evidence.
    if room_edit_decision(local_room_role(acting), RoomEditKind::DurableContent)
        != RoomEditDecision::Allow
    {
        return Err(format!(
            "{} may not make durable room-content edits",
            acting.as_str()
        ));
    }

    let artifact = artifact.clone();
    let id = artifact.id.clone();
    match recorder
        .record_verdict(artifact, acting.clone(), verdict)
        .await
    {
        Ok(_) => Ok((
            handler::render_verdict_recorded(&id, verdict),
            Some(RoomEvent::PatchReviewed {
                artifact: id,
                reviewer: acting.clone(),
                verdict,
            }),
        )),
        Err(PatchReviewError::Refused(message)) => Err(message),
    }
}
