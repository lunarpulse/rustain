//! Effect shell for the `peer` family (Story 18.4b).
//!
//! Everything here is I/O: reading `.rustain/p2p.json`, appending to the durable
//! room journal, writing the allowlist, prompting a terminal, and pushing blocks
//! into `TuiState`. Every *decision* is delegated to
//! [`crate::domain::services::peer_admission`] and every *string* to
//! [`crate::adapters::cli::peer::rows`], so the CLI face and the `/peer` face
//! cannot diverge. ⛔ Two cores is the defect this module exists to prevent.
//!
//! # Durable-first, following the room-role seam verbatim (ruling A9)
//!
//! Every state change appends to the journal **before** anything else runs. If
//! the append fails, the allowlist is untouched, no bus event is emitted and no
//! success line prints. The order is: gate → resolve target → durable append →
//! config write → message. A config write that fails *after* a successful append
//! reports that explicitly rather than printing success: a record of a pin that
//! does not admit is a lie the operator must be told about.
//!
//! # Why the journal append precedes the config write
//!
//! Both orders can fail halfway. Appending first can leave a record of a pin
//! that is not in effect; writing first can leave a peer admitted with no record
//! of when or by whom. The second is worse — silent admission is the failure this
//! whole surface exists to prevent — so the journal goes first, and the partial
//! state that remains possible is the one that is loud.

use std::io::Write as _;

use crate::adapters::cli::peer::PeerAction;
use crate::adapters::cli::peer::rows;
use crate::adapters::cli::peer::{add, invite, list, ping, revoke, send, show};
use crate::adapters::daemon::protocol::{PeerOwnerOutcome, PeerOwnerRequest};
use crate::adapters::p2p_config::{
    load_workspace_p2p_config, pin_peer_in_workspace_config, remove_peer_from_workspace_config,
};
use crate::adapters::p2p_reach::record_peer_reach;
use crate::adapters::pair_journal::{JournalError, PairJournal, RevokeOutcome};
use crate::adapters::tui::decision_queue::{self, PendingPeerAdd};
use crate::adapters::tui::state::TuiState;
use crate::domain::models::{
    P2pConfigState, PeerAdmissionOutcome, PeerId, PeerTicket, PinnedKey, RoomEvent,
};
use crate::domain::ports::PeerAddress;
use crate::domain::services::peer_admission::{
    PeerImportVerdict, PeerRevokeVerdict, peer_import_verdict, peer_revoke_verdict, peer_roster,
};
use crate::domain::services::peer_reach_filter::{ReachRefusal, imported_reach};
use crate::infrastructure::paths::{workspace_p2p_config_path, workspace_p2p_reach_path};
use crate::infrastructure::runtime::app_state::AppState;

/// The relay mode this workspace composed, as every peer surface must state it.
///
/// ⚑ One read, one value, handed to every renderer. Two reads could disagree if
/// the file changed between them, and two surfaces contradicting each other
/// about which relay this host uses is exactly the asymmetric knowledge the
/// disclosure exists to prevent.
fn relay_state(workspace: &std::path::Path) -> crate::domain::models::RelayConfigState {
    crate::adapters::relay_config::load_workspace_relay_config(
        &crate::infrastructure::paths::workspace_relay_config_path(workspace),
    )
}

/// Run one `peer` verb from the CLI.
///
/// Intercepted in `startup.rs` before provider construction: reading and writing
/// a local allowlist is offline-safe and non-billable, exactly like `team log`.
pub(crate) async fn run_cli(action: &PeerAction) -> anyhow::Result<()> {
    let workspace = crate::infrastructure::paths::workspace_dir()?;
    let config_path = workspace_p2p_config_path(&workspace);
    // ⚑ Read once, per invocation, and handed to every renderer: the reach
    // copy, the `--json` `reach` value and the relay disclosure must all
    // describe the **same** composed mode, or one surface contradicts another.
    let relay = relay_state(&workspace);
    let mut stdout = std::io::stdout();
    match action {
        PeerAction::Invite { ttl, qr, name } => {
            let ttl_seconds = match ttl.as_deref() {
                Some(spec) => invite::parse_ttl(spec).map_err(|error| anyhow::anyhow!(error))?,
                None => invite::DEFAULT_TTL_SECONDS,
            };
            let ticket = mint_local_ticket(&workspace, ttl_seconds, name.clone())?;
            invite::render_invite(
                &ticket,
                crossterm::terminal::size().ok(),
                *qr,
                &relay,
                &mut stdout,
            )
        }
        PeerAction::Add {
            alias,
            ticket,
            allow_local_addresses,
        } => {
            run_cli_add(
                &workspace,
                &config_path,
                alias,
                ticket,
                *allow_local_addresses,
                &mut stdout,
            )
            .await
        }
        PeerAction::Ping {
            alias,
            count,
            interval,
        } => {
            let count = ping::validate_count(*count).map_err(|error| anyhow::anyhow!(error))?;
            let interval = match interval.as_deref() {
                Some(spec) => ping::parse_interval(spec).map_err(|error| anyhow::anyhow!(error))?,
                None => std::time::Duration::ZERO,
            };
            // A confirmed pairing is reached through the one running transport
            // owner, with the ordinary message and consent semantics unchanged. No
            // fallback to an endpoint of this process: if the owner is not there,
            // nothing is sent.
            // The route is decided by the durable current route authority (the
            // persisted paired route), never by prunable history; an unreadable
            // one in a workspace that has paired sends nothing.
            let routing = crate::adapters::p2p_reach::owner_routing(
                &crate::infrastructure::paths::workspace_p2p_reach_path(&workspace),
                alias,
                PairJournal::for_workspace(&workspace).exists(),
            );
            if let crate::adapters::p2p_reach::OwnerRouting::Unreadable(reason) = &routing {
                anyhow::bail!(
                    "Nothing was sent: this workspace has paired, and the saved routes could not \
                     be read ({reason}). Fix .rustain/p2p-reach.json first; no second endpoint \
                     was started."
                );
            }
            // Mode and target come from ONE resolution: the same read of the roster
            // and the saved routes says where this peer is reached and whether that
            // route is a pairing's. A pairing committed a moment later cannot turn
            // an ordinary decision into a bind of the paired route.
            match resolve_ping_route(&workspace, &config_path, alias) {
                Err(refusal) => {
                    writeln!(stdout, "{}", rows::ping_refusal_text(alias, &refusal))?;
                    anyhow::bail!("peer ping refused before anything was sent");
                }
                Ok((_, _, _, true)) => {
                    run_cli_via_owner(
                        &workspace,
                        &config_path,
                        alias,
                        PeerOwnerRequest::Ping {
                            alias: alias.clone(),
                            count,
                            interval_ms: u64::try_from(interval.as_millis()).unwrap_or(u64::MAX),
                        },
                        &mut stdout,
                    )
                    .await
                }
                Ok((peer_id, address, relay, false)) => {
                    run_cli_ping(
                        &workspace,
                        alias,
                        (peer_id, address, relay),
                        count,
                        interval,
                        &mut stdout,
                    )
                    .await
                }
            }
        }
        PeerAction::Probe { alias } => {
            run_cli_via_owner(
                &workspace,
                &config_path,
                alias,
                PeerOwnerRequest::Probe {
                    alias: alias.clone(),
                },
                &mut stdout,
            )
            .await
        }
        PeerAction::Send {
            alias,
            mode,
            ask,
            reply_to,
            thread,
            wait,
        } => {
            let mut body = String::new();
            // One byte over the limit is enough to refuse; nothing larger is read.
            std::io::Read::read_to_string(
                &mut std::io::Read::take(std::io::stdin(), send::MAX_SEND_BYTES as u64 + 1),
                &mut body,
            )?;
            run_cli_send(
                &workspace,
                &config_path,
                SendArgs {
                    alias,
                    mode: (*mode).into(),
                    ask: ask.map(Into::into),
                    reply_to: reply_to.as_deref(),
                    thread: thread.as_deref(),
                    wait: std::time::Duration::from_secs(*wait),
                    body,
                },
                &mut stdout,
            )
            .await
        }
        PeerAction::Share {
            alias,
            artifact,
            topic,
            summary,
        } => {
            run_cli_share(
                &workspace,
                &config_path,
                alias,
                artifact,
                topic,
                summary.as_deref(),
                &mut stdout,
            )
            .await
        }
        PeerAction::List { json } => {
            let config = load_workspace_p2p_config(&config_path);
            list::render_peer_list(
                &peer_roster(&config),
                list::listen_flag(&config_path),
                &relay,
                *json,
                &mut stdout,
            )
        }
        PeerAction::Show { alias } => {
            let config = load_workspace_p2p_config(&config_path);
            show::render_peer_show(alias, &config, &relay, &mut stdout)
        }
        PeerAction::Revoke { target, now } => {
            if *now {
                writeln!(stdout, "{}", revoke::NOW_IS_A_NO_OP)?;
            }
            let message = revoke_peer(&workspace, &config_path, target).await;
            writeln!(stdout, "{}", message.text)?;
            if message.failed {
                anyhow::bail!("peer revoke did not complete");
            }
            Ok(())
        }
    }
}

/// `peer add` on the CLI: decode, decide, confirm on a terminal, then record.
async fn run_cli_add(
    workspace: &std::path::Path,
    config_path: &std::path::Path,
    alias: &str,
    blob: &str,
    allow_local_addresses: bool,
    out: &mut impl std::io::Write,
) -> anyhow::Result<()> {
    let now = chrono::Utc::now();
    let decoded = match PeerTicket::decode(blob, now.timestamp()) {
        Ok(ticket) => ticket,
        Err(error) => {
            writeln!(out, "{}", add::AddRefusal::Ticket(error).message())?;
            anyhow::bail!("peer add refused the ticket");
        }
    };
    let offered_id = decoded
        .peer_id()
        .map_err(|error| anyhow::anyhow!("could not derive the offered peer id: {error}"))?;
    let config = load_workspace_p2p_config(config_path);
    // D15 — the claimed reach is untrusted remote input and is filtered **before**
    // anything is persisted or dialed. A refusal here refuses the whole import:
    // silently dropping the address while keeping the pin would leave the operator
    // believing they can reach a peer they cannot.
    let offered_reach = match imported_reach(&decoded.addresses, &offered_id, allow_local_addresses)
    {
        Ok(reach) => reach,
        Err(refusal) => {
            writeln!(out, "{}", refusal.message())?;
            anyhow::bail!("peer add refused the ticket's network address");
        }
    };
    match peer_import_verdict(alias, &decoded.offered_key, &config) {
        // Ruling P7 — the shipped flow early-returned here, and every daemon
        // restart changes the ephemeral port, so a restarted peer would have been
        // permanently undialable unless the operator revoked its trust identity
        // first: destroying admission to fix an address. This is the refresh path
        // that avoids that: same alias, same key, consented, expiry-rechecked,
        // and ⛔ no first-contact trust decision is re-run.
        PeerImportVerdict::AlreadyPinned => {
            run_cli_reach_refresh(
                workspace,
                config_path,
                alias,
                &decoded,
                &offered_id,
                offered_reach.as_ref(),
                out,
            )
            .await
        }
        PeerImportVerdict::AlreadyPinnedAs {
            alias: on_file_alias,
        } => {
            writeln!(
                out,
                "{}",
                add::AddRefusal::AlreadyPinnedAs {
                    alias: on_file_alias,
                }
                .message()
            )?;
            anyhow::bail!("peer add refused a second alias for one identity");
        }
        PeerImportVerdict::InvalidAlias => {
            writeln!(out, "{}", add::AddRefusal::InvalidAlias.message())?;
            anyhow::bail!("peer add refused an invalid alias");
        }
        PeerImportVerdict::RefuseUnreadable { reason } => {
            writeln!(out, "{}", add::AddRefusal::Unreadable { reason }.message())?;
            anyhow::bail!("peer add refused to overwrite an unreadable allowlist");
        }
        PeerImportVerdict::KeyMismatch { on_file } => {
            let outcome = record_key_mismatch(workspace, alias, &on_file, &offered_id).await;
            writeln!(out, "{}", outcome.text)?;
            anyhow::bail!("peer add refused: key mismatch");
        }
        PeerImportVerdict::Pin => {
            // ⛔ No terminal is not permission to proceed.
            if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                writeln!(out, "{}", add::AddRefusal::NoTerminal.message())?;
                anyhow::bail!("peer add needs an interactive terminal");
            }
            let card = rows::confirm_card_text(alias, &decoded, &offered_id);
            let mut stdin = std::io::BufReader::new(std::io::stdin());
            if !add::confirm_on_terminal(&card, &mut stdin, out)? {
                writeln!(out, "{}", add::AddRefusal::Declined.message())?;
                anyhow::bail!("peer add was cancelled at the confirm");
            }
            if let Err(error) = decoded.check_expiry(chrono::Utc::now().timestamp()) {
                writeln!(out, "{}", add::AddRefusal::Ticket(error).message())?;
                anyhow::bail!("peer add refused: the ticket expired before confirmation");
            }
            let outcome = record_pin(
                workspace,
                config_path,
                alias,
                &decoded.offered_key,
                &offered_id,
            )
            .await;
            writeln!(out, "{}", outcome.text)?;
            if outcome.failed {
                anyhow::bail!("peer add did not complete");
            }
            // AC3 — reach lands **after** the confirm, the expiry re-check and the
            // pin. Every refusal above wrote nothing, and this write revalidates
            // the alias→key binding inside its own transaction.
            if let Some(problem) = write_imported_reach(
                workspace,
                config_path,
                alias,
                &offered_id,
                offered_reach.as_ref(),
            ) {
                writeln!(out, "{problem}")?;
                anyhow::bail!("peer add recorded the pin but not the address");
            }
            Ok(())
        }
    }
}

/// Persist an already-filtered bundle beside a pin, or say what went wrong.
///
/// Returns `None` when there was nothing to write (the honest empty case) or the
/// write succeeded. A failure here is reported explicitly rather than swallowed:
/// a pin whose address did not land means `peer ping` will refuse, and the
/// operator has to be told which half happened.
fn write_imported_reach(
    workspace: &std::path::Path,
    config_path: &std::path::Path,
    alias: &str,
    peer_id: &PeerId,
    address: Option<&PeerAddress>,
) -> Option<String> {
    let reach_path = workspace_p2p_reach_path(workspace);
    let Some(address) = address else {
        // The honest empty case **must still write** when an entry already
        // exists: whatever is filed under this alias was recorded against a
        // previous key's ticket, and a stale address must not outlive the
        // trust decision that justified it.
        return match crate::adapters::p2p_reach::clear_peer_reach(&reach_path, alias) {
            Ok(()) => None,
            Err(error) => Some(format!(
                "The key is pinned, but a stale network address under {alias} could not be \
                 cleared ({error}). `rustain peer ping {alias}` will say this peer is not \
                 dialable rather than dial the old address."
            )),
        };
    };
    match record_peer_reach(
        &reach_path,
        config_path,
        alias,
        peer_id,
        address,
        chrono::Utc::now().timestamp(),
    ) {
        Ok(()) => None,
        Err(error) => Some(format!(
            "The key is pinned, but the network address could not be recorded ({error}). This \
             peer is admitted and NOT dialable; `rustain peer ping {alias}` will say so. Nothing \
             else was changed."
        )),
    }
}

/// The reach-only refresh for a peer whose key is already pinned (ruling P7).
///
/// ⚠ It changes **only** where this host dials them. The pinned key is untouched,
/// no admission record is appended, and no first-contact trust decision is
/// re-run — because none is being made. What it does need is the same consent
/// gate as an import: this host is about to dial addresses a ticket named, and
/// that is a decision.
async fn run_cli_reach_refresh(
    workspace: &std::path::Path,
    config_path: &std::path::Path,
    alias: &str,
    ticket: &PeerTicket,
    peer_id: &PeerId,
    address: Option<&PeerAddress>,
    out: &mut impl std::io::Write,
) -> anyhow::Result<()> {
    let Some(address) = address else {
        writeln!(
            out,
            "{}",
            rows::nothing_changed_text("This key is already pinned", alias)
        )?;
        return Ok(());
    };
    let on_file =
        crate::adapters::p2p_reach::load_workspace_p2p_reach(&workspace_p2p_reach_path(workspace))
            .store()
            .and_then(|store| store.peer(alias))
            .map(|reach| (reach.address.clone(), reach.paired));
    if on_file.as_ref().is_some_and(|(_, paired)| *paired) {
        writeln!(
            out,
            "{}",
            rows::nothing_changed_text(
                "This peer is paired and its route comes from the pairing",
                alias
            )
        )?;
        return Ok(());
    }
    let on_file = on_file.map(|(address, _)| address);
    if on_file.as_ref() == Some(address) {
        writeln!(
            out,
            "{}",
            rows::nothing_changed_text(
                "This key is already pinned and its address is already on file",
                alias
            )
        )?;
        return Ok(());
    }
    // ⛔ No terminal is not permission to proceed here either.
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        writeln!(out, "{}", add::AddRefusal::NoTerminal.message())?;
        anyhow::bail!("peer add needs an interactive terminal");
    }
    let card = rows::reach_refresh_card_text(alias, ticket, peer_id);
    let mut stdin = std::io::BufReader::new(std::io::stdin());
    if !add::confirm_on_terminal(&card, &mut stdin, out)? {
        writeln!(out, "{}", add::AddRefusal::Declined.message())?;
        anyhow::bail!("peer add was cancelled at the confirm");
    }
    if let Err(error) = ticket.check_expiry(chrono::Utc::now().timestamp()) {
        writeln!(out, "{}", add::AddRefusal::Ticket(error).message())?;
        anyhow::bail!("peer add refused: the ticket expired before confirmation");
    }
    match record_peer_reach(
        &workspace_p2p_reach_path(workspace),
        config_path,
        alias,
        peer_id,
        address,
        chrono::Utc::now().timestamp(),
    ) {
        Ok(()) => {
            writeln!(out, "{}", rows::reach_refreshed_text(alias, peer_id))?;
            Ok(())
        }
        Err(error) => {
            writeln!(
                out,
                "The network address could not be recorded ({error}). Nothing was changed — the \
                 pinned key and the address already on file both stand."
            )?;
            anyhow::bail!("peer add did not update the address");
        }
    }
}

/// [`resolve_ping_target`] plus whether the route it found is a pairing's, both
/// from one read of the roster and of the saved routes.
pub(crate) fn resolve_ping_route(
    workspace: &std::path::Path,
    config_path: &std::path::Path,
    alias: &str,
) -> Result<(PeerId, PeerAddress, crate::domain::models::RelayMode, bool), ping::PingRefusal> {
    resolve_ping(workspace, config_path, alias)
}

/// Resolve an alias to the identity and address `peer ping` would use.
///
/// ⚠ Every refusal happens **here**, before anything is bound or dialed: an
/// unknown or unpinned alias must never produce a socket.
pub(crate) fn resolve_ping_target(
    workspace: &std::path::Path,
    config_path: &std::path::Path,
    alias: &str,
) -> Result<(PeerId, PeerAddress, crate::domain::models::RelayMode), ping::PingRefusal> {
    resolve_ping(workspace, config_path, alias)
        .map(|(peer, address, relay, _)| (peer, address, relay))
}

fn resolve_ping(
    workspace: &std::path::Path,
    config_path: &std::path::Path,
    alias: &str,
) -> Result<(PeerId, PeerAddress, crate::domain::models::RelayMode, bool), ping::PingRefusal> {
    let peers = match load_workspace_p2p_config(config_path) {
        P2pConfigState::Present(peers) => peers,
        P2pConfigState::Absent => return Err(ping::PingRefusal::UnknownAlias),
        P2pConfigState::Malformed { reason } => {
            return Err(ping::PingRefusal::LocalFault { reason });
        }
    };
    let entry = peers
        .iter()
        .find(|peer| peer.id == alias)
        .ok_or(ping::PingRefusal::UnknownAlias)?;
    let peer_id = entry.pinned_identity().ok_or(ping::PingRefusal::Unpinned)?;
    // The one builder (AC4). ⛔ Never an inline map: the daemon listener and this
    // verb must read reach through the same symbol or they can disagree about who
    // is dialable.
    //
    // ⚑ And it is filtered by the same relay set the client endpoint below is
    // composed with (18.4c, D13) — ⛔ a `peer ping` that dialed what the daemon
    // refuses would be the mode-honoured-in-one-bind defect wearing a verb.
    let relay = crate::adapters::relay_config::load_workspace_relay_config(
        &crate::infrastructure::paths::workspace_relay_config_path(workspace),
    )
    .mode();
    let relay_set = crate::adapters::relay_config::relay_url_set(&relay);
    let mut dial_map =
        crate::adapters::p2p_reach::peer_dial_map_from_workspace(workspace, &relay_set);
    let paired = dial_map.is_paired(&peer_id);
    let address = match dial_map.remove(&peer_id) {
        Some(address) => address,
        None if dial_map.excluded_by_relay_set(alias) => {
            return Err(ping::PingRefusal::RelayNotConfigured);
        }
        None => return Err(ping::PingRefusal::NoReach),
    };
    Ok((peer_id, address, relay, paired))
}

/// `peer ping` on the CLI for an ordinary (not paired) route, already resolved:
/// dial, send, report what the peer said.
async fn run_cli_ping(
    workspace: &std::path::Path,
    alias: &str,
    target: (PeerId, PeerAddress, crate::domain::models::RelayMode),
    count: u32,
    interval: std::time::Duration,
    out: &mut impl std::io::Write,
) -> anyhow::Result<()> {
    let (peer_id, address, relay) = target;
    #[cfg(not(feature = "p2p"))]
    {
        let _ = (&peer_id, &address, &relay, count, interval, workspace);
        writeln!(
            out,
            "{}",
            rows::ping_refusal_text(alias, &ping::PingRefusal::FeatureDisabled)
        )?;
        anyhow::bail!("this build was compiled without the peer transport");
    }
    #[cfg(feature = "p2p")]
    {
        send_ping_frames(
            workspace, alias, &peer_id, address, &relay, count, interval, out,
        )
        .await
    }
}

/// Why a request to the transport owner produced no answer.
pub(crate) enum OwnerCallError {
    /// No daemon is running for this workspace.
    NoDaemon,
    /// A daemon is there but the exchange failed; nothing is claimed.
    Failed(String),
}

/// Send one request to the running transport owner and read its answer.
///
/// The connection is a **read-only** trusted-local attach: the daemon grants it no
/// write access, so no writer lease is taken, held or disturbed, no approval is
/// shown to or answered by this client, and nothing is bound locally. Streamed
/// events are skipped; the answer is the first `PeerOwnerResult`.
pub(crate) async fn owner_call(
    workspace: &std::path::Path,
    request: PeerOwnerRequest,
) -> Result<PeerOwnerOutcome, OwnerCallError> {
    use crate::adapters::daemon::attach_client::{OneShotAttachError, attach_one_shot_observer};
    use crate::adapters::daemon::protocol::{ClientFrame, DaemonFrame, read_frame, write_frame};

    let exchange = async {
        let (mut reader, mut writer) = match attach_one_shot_observer(workspace).await {
            Ok(connection) => connection,
            Err(OneShotAttachError::NoDaemon) => return Err(OwnerCallError::NoDaemon),
            Err(error) => return Err(OwnerCallError::Failed(error.to_string())),
        };
        write_frame(&mut writer, &ClientFrame::PeerOwner { request })
            .await
            .map_err(|error| OwnerCallError::Failed(error.to_string()))?;
        loop {
            match read_frame::<_, DaemonFrame>(&mut reader).await {
                Ok(Some(DaemonFrame::PeerOwnerResult { outcome })) => return Ok(outcome),
                Ok(Some(DaemonFrame::Error(error))) => {
                    return Err(OwnerCallError::Failed(error.to_string()));
                }
                Ok(Some(_)) => continue,
                Ok(None) => {
                    return Err(OwnerCallError::Failed(
                        "the daemon closed the connection before answering".to_owned(),
                    ));
                }
                Err(error) => return Err(OwnerCallError::Failed(error.to_string())),
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(300), exchange)
        .await
        .unwrap_or_else(|_| {
            Err(OwnerCallError::Failed(
                "the daemon did not answer in time".to_owned(),
            ))
        })
}

/// `peer probe`, and `peer ping` for a paired peer: resolve here (so a refusal
/// happens before anything is asked of the owner), then let the running owner do
/// the work and print exactly what it rendered.
async fn run_cli_via_owner(
    workspace: &std::path::Path,
    config_path: &std::path::Path,
    alias: &str,
    request: PeerOwnerRequest,
    out: &mut impl std::io::Write,
) -> anyhow::Result<()> {
    use crate::adapters::cli::peer::probe;

    let probing = matches!(request, PeerOwnerRequest::Probe { .. });
    if let Err(refusal) = resolve_ping_target(workspace, config_path, alias) {
        let text = if probing {
            probe::probe_refusal_text(alias, &refusal)
        } else {
            rows::ping_refusal_text(alias, &refusal)
        };
        writeln!(out, "{text}")?;
        anyhow::bail!("peer command refused before anything was sent");
    }
    match owner_call(workspace, request).await {
        Ok(PeerOwnerOutcome::Rendered { text, failed }) => {
            write!(out, "{text}")?;
            if !text.ends_with('\n') {
                writeln!(out)?;
            }
            if failed {
                anyhow::bail!("peer command did not complete");
            }
            Ok(())
        }
        Ok(PeerOwnerOutcome::Done) => Ok(()),
        Ok(PeerOwnerOutcome::Refused { reason }) => {
            writeln!(out, "{reason}")?;
            anyhow::bail!("peer command refused before anything was sent");
        }
        Ok(PeerOwnerOutcome::Submitted { .. } | PeerOwnerOutcome::Events { .. }) => {
            writeln!(
                out,
                "The running daemon answered a different request than the one asked."
            )?;
            anyhow::bail!("peer command did not complete");
        }
        Err(OwnerCallError::NoDaemon) => {
            writeln!(out, "{}", probe::no_owner_text())?;
            anyhow::bail!("peer command refused: no running transport owner");
        }
        Err(OwnerCallError::Failed(reason)) => {
            writeln!(
                out,
                "The running daemon did not complete the request ({reason}). Nothing is claimed \
                 about the peer."
            )?;
            anyhow::bail!("peer command did not complete");
        }
    }
}

/// What `peer send` was asked to do, once the arguments were read.
struct SendArgs<'a> {
    alias: &'a str,
    mode: crate::domain::models::conversation_delivery::DeliveryMode,
    ask: Option<crate::domain::models::conversation_delivery::AskAddressee>,
    reply_to: Option<&'a str>,
    thread: Option<&'a str>,
    wait: std::time::Duration,
    body: String,
}

/// `peer send`: refuse locally what can be refused, hand the message to the
/// running owner, then stream its body-free receipts until the attempt settles or
/// the deadline passes. Takes no writer lease and never resends: whatever the
/// owner answers, this loop only asks again how the same attempt stands.
async fn run_cli_send(
    workspace: &std::path::Path,
    config_path: &std::path::Path,
    args: SendArgs<'_>,
    out: &mut impl std::io::Write,
) -> anyhow::Result<()> {
    use crate::adapters::cli::peer::probe;
    use crate::adapters::daemon::protocol::ConverseIntent;
    use crate::domain::models::conversation_delivery::{DeliveryReceipt, ThreadId};

    let alias = args.alias;
    let refuse = |out: &mut dyn std::io::Write, refusal: send::SendRefusal| -> anyhow::Result<()> {
        writeln!(out, "{}", send::refusal_text(alias, &refusal))?;
        anyhow::bail!("peer send refused before anything was sent")
    };
    if let Err(refusal) = send::validate_body(&args.body) {
        return refuse(out, refusal);
    }
    let intent = match (args.reply_to, args.ask) {
        (Some(text), _) => match send::parse_reply_to(text) {
            Some((thread, message)) => ConverseIntent::Reply { thread, message },
            None => return refuse(out, send::SendRefusal::BadReplyTo),
        },
        (None, Some(addressee)) => ConverseIntent::Ask(addressee),
        (None, None) => ConverseIntent::Text,
    };
    if args
        .thread
        .is_some_and(|thread| ThreadId::parse(thread).is_err())
    {
        return refuse(out, send::SendRefusal::BadThread);
    }
    if let Err(refusal) = resolve_ping_target(workspace, config_path, alias) {
        writeln!(
            out,
            "{}",
            rows::ping_refusal_text(alias, &refusal).replacen("Cannot ping", "Cannot send to", 1)
        )?;
        anyhow::bail!("peer send refused before anything was sent");
    }
    let request = PeerOwnerRequest::Converse {
        alias: alias.to_owned(),
        mode: args.mode,
        intent,
        thread: args.thread.map(str::to_owned),
        body: crate::adapters::daemon::protocol::RedactedText::new(args.body),
    };
    let mut call = |request| owner_call(workspace, request);
    let submitted = match call(request).await {
        Ok(PeerOwnerOutcome::Submitted {
            attempt,
            thread,
            message,
        }) => (attempt, thread, message),
        Ok(PeerOwnerOutcome::Refused { reason }) => {
            writeln!(out, "{reason}")?;
            anyhow::bail!("peer send refused before anything was sent");
        }
        Ok(_) => {
            writeln!(
                out,
                "The running daemon answered unexpectedly. Nothing is claimed about the peer."
            )?;
            anyhow::bail!("peer send did not complete");
        }
        Err(OwnerCallError::NoDaemon) => {
            writeln!(out, "{}", probe::no_owner_text())?;
            anyhow::bail!("peer send refused: no running transport owner");
        }
        Err(OwnerCallError::Failed(reason)) => {
            writeln!(
                out,
                "The running daemon did not complete the request ({reason}). Nothing is claimed \
                 about the peer."
            )?;
            anyhow::bail!("peer send did not complete");
        }
    };
    writeln!(
        out,
        "{}",
        send::submitted_text(alias, &submitted.1, &submitted.2)
    )?;
    let last = follow_attempt(&mut call, alias, &submitted.0, args.wait, out).await?;
    match last {
        Some(
            DeliveryReceipt::Refused(_) | DeliveryReceipt::NotSent(_) | DeliveryReceipt::Unknown(_),
        ) => anyhow::bail!("peer send did not reach a delivered state"),
        _ => Ok(()),
    }
}

/// Stream one attempt's events, body-free, until it is terminal or `wait` passes.
/// Returns the last non-late receipt seen.
async fn follow_attempt<F, Fut>(
    call: &mut F,
    alias: &str,
    attempt: &str,
    wait: std::time::Duration,
    out: &mut impl std::io::Write,
) -> anyhow::Result<Option<crate::domain::models::conversation_delivery::DeliveryReceipt>>
where
    F: FnMut(PeerOwnerRequest) -> Fut,
    Fut: Future<Output = Result<PeerOwnerOutcome, OwnerCallError>>,
{
    let deadline = tokio::time::Instant::now() + wait;
    let mut after = 0_u32;
    let mut last = None;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            writeln!(out, "{}", send::deadline_text(alias, wait.as_secs()))?;
            return Ok(last);
        }
        let step = remaining.min(std::time::Duration::from_secs(10));
        let request = PeerOwnerRequest::Observe {
            attempt: attempt.to_owned(),
            after,
            wait_ms: u64::try_from(step.as_millis()).unwrap_or(u64::MAX),
        };
        match call(request).await {
            Ok(PeerOwnerOutcome::Events { observation }) => {
                for event in &observation.events {
                    writeln!(
                        out,
                        "{}",
                        send::receipt_text(alias, &event.receipt, event.late)
                    )?;
                    if !event.late {
                        last = Some(event.receipt.clone());
                    }
                }
                after = u32::try_from(observation.next).unwrap_or(u32::MAX);
                if observation.terminal {
                    return Ok(last);
                }
            }
            Ok(PeerOwnerOutcome::Refused { reason }) => {
                writeln!(out, "{reason}")?;
                anyhow::bail!("peer send could not follow the attempt");
            }
            Ok(_) | Err(_) => {
                writeln!(
                    out,
                    "Lost touch with the daemon while following. The message may have been \
                     delivered; do not resend blindly."
                )?;
                anyhow::bail!("peer send could not follow the attempt");
            }
        }
    }
}

/// Take a revoked peer's route back from the running owner, if there is one.
///
/// After the fact: the revoke is already effective (every frame re-reads the
/// roster), so this drops the route and any warm connection of this host's own. No
/// owner running is not a failure. A running owner that could not do it is said
/// aloud, so the operator is never told more than happened.
async fn drop_owner_route(workspace: &std::path::Path, peer: &PeerId) -> Option<String> {
    let request = PeerOwnerRequest::RemoveRoute {
        peer: peer.as_str().to_owned(),
    };
    match tokio::time::timeout(
        std::time::Duration::from_secs(3),
        owner_call(workspace, request),
    )
    .await
    {
        Ok(Ok(PeerOwnerOutcome::Done)) | Ok(Err(OwnerCallError::NoDaemon)) => None,
        Ok(Ok(PeerOwnerOutcome::Refused { reason })) => Some(reason),
        Ok(Ok(_)) => Some("the running daemon answered unexpectedly".to_owned()),
        Ok(Err(OwnerCallError::Failed(reason))) => Some(reason),
        Err(_) => Some("the running daemon did not answer in time".to_owned()),
    }
}

/// Largest `--count` the transport owner accepts over its local IPC.
#[cfg(all(unix, feature = "p2p"))]
const OWNER_MAX_PING_COUNT: u32 = 1_000;
/// Longest `--interval` the transport owner accepts over its local IPC, in ms.
#[cfg(all(unix, feature = "p2p"))]
const OWNER_MAX_INTERVAL_MS: u64 = 600_000;
/// Probe and ping requests served at once; more are refused, never queued.
#[cfg(all(unix, feature = "p2p"))]
const OWNER_MAX_CONCURRENT: usize = 4;
/// Conversation followers served at once, from a pool of their own.
#[cfg(all(unix, feature = "p2p"))]
const OWNER_MAX_OBSERVERS: usize = 8;
/// Longest one observation request waits for news, in ms.
#[cfg(all(unix, feature = "p2p"))]
const OWNER_MAX_OBSERVE_MS: u64 = 30_000;
/// Route steps (stage, remove) served at once, from a pool of their own: a revoke
/// must never wait behind, or be refused because of, long-running pings.
#[cfg(all(unix, feature = "p2p"))]
const OWNER_CONTROL_SLOTS: usize = 2;

/// The running daemon's peer transport, as its local IPC drives it (Story 26.2,
/// ADR-26-2-01 §5).
///
/// It owns nothing new: the transport, the identity key and the workspace are the
/// daemon's own. Every request names an alias; the route, pin and relay come from
/// the files on disk each time, so what a CLI process can cause here is exactly
/// what the operator's own roster already allows, no more. A request does not take
/// the writer lease, answers no dialog and opens no conversation: a probe is a
/// content-free challenge, and a ping is the ordinary signed frame whose delivery
/// still waits on the receiver's consent.
#[cfg(all(unix, feature = "p2p"))]
pub(crate) struct TransportOwner {
    transport: std::sync::Arc<crate::adapters::iroh::IrohPeerTransport>,
    workspace: std::path::PathBuf,
    signer: crate::adapters::rap::AgentSigner,
    slots: tokio::sync::Semaphore,
    control: tokio::sync::Semaphore,
    /// Serializes every step that turns durable state into a live route (resolve,
    /// then stage) with route removal: a stage that resolved a pin before a revoke
    /// cannot resume and install its old resolution after the removal.
    reconcile: tokio::sync::Mutex<()>,
    /// Followers of conversation attempts, from a pool of their own: a long
    /// observation must never take a slot a revoke or a probe needs.
    observers: tokio::sync::Semaphore,
    /// The paired-conversation sender. `None` in every composition until slice 6
    /// (nothing can bind one outside tests), so `Converse` is refused and nothing
    /// is ever written to a peer by it.
    conversation: Option<std::sync::Arc<crate::adapters::rap::ConversationLink>>,
}

#[cfg(all(unix, feature = "p2p"))]
impl TransportOwner {
    pub(crate) fn new(
        transport: std::sync::Arc<crate::adapters::iroh::IrohPeerTransport>,
        workspace: std::path::PathBuf,
        signer: crate::adapters::rap::AgentSigner,
    ) -> Self {
        Self {
            transport,
            workspace,
            signer,
            slots: tokio::sync::Semaphore::new(OWNER_MAX_CONCURRENT),
            control: tokio::sync::Semaphore::new(OWNER_CONTROL_SLOTS),
            reconcile: tokio::sync::Mutex::new(()),
            observers: tokio::sync::Semaphore::new(OWNER_MAX_OBSERVERS),
            conversation: None,
        }
    }

    /// One conversation message: resolve the pinned peer, authorize nothing the
    /// operator did not (the CLI is the operator), and hand it to the link. The
    /// answer is ids only.
    async fn converse(
        &self,
        alias: &str,
        mode: crate::domain::models::conversation_delivery::DeliveryMode,
        intent: crate::adapters::daemon::protocol::ConverseIntent,
        thread: Option<String>,
        body: String,
    ) -> PeerOwnerOutcome {
        use crate::adapters::daemon::protocol::ConverseIntent;
        use crate::domain::models::conversation_delivery::{
            DeliveryIntent, DeliveryReceipt, LocalAuthor, Principal, ThreadId,
        };
        let refuse = |reason: String| PeerOwnerOutcome::Refused { reason };
        let Some(link) = &self.conversation else {
            return refuse(send::not_enabled_text());
        };
        if send::validate_body(&body).is_err() {
            return refuse(send::refusal_text(alias, &send::SendRefusal::TooLarge));
        }
        let reconcile = self.reconcile.lock().await;
        let (peer, address) = match self.resolve(alias).await {
            Ok(target) => target,
            Err(refusal) => {
                return refuse(rows::ping_refusal_text(alias, &refusal).replacen(
                    "Cannot ping",
                    "Cannot send to",
                    1,
                ));
            }
        };
        if let Err(error) = self.ensure_route(&peer, &address, false).await {
            return refuse(rows::ping_refusal_text(
                alias,
                &ping::PingRefusal::DialFailed {
                    reason: error.to_string(),
                },
            ));
        }
        drop(reconcile);
        let thread = match thread.as_deref().map(ThreadId::parse) {
            None => None,
            Some(Ok(thread)) => Some(thread),
            Some(Err(_)) => {
                return refuse(send::refusal_text(alias, &send::SendRefusal::BadThread));
            }
        };
        let intent = match intent {
            ConverseIntent::Text => DeliveryIntent::Text,
            ConverseIntent::Ask(addressee) => DeliveryIntent::Ask(addressee),
            ConverseIntent::Reply { thread, message } => {
                let found = link.open_asks().into_iter().find(|(handle, _)| {
                    handle.thread.as_str() == thread
                        && handle.message.as_str() == message
                        && matches!(&handle.asker, Principal::Paired { peer: asker, .. } if *asker == peer)
                });
                match found {
                    Some((handle, _)) => DeliveryIntent::Reply(handle),
                    None => {
                        return refuse(format!(
                            "Cannot send to {alias}: there is no open ask {thread}/{message} from \
                             it. Nothing was sent."
                        ));
                    }
                }
            }
        };
        let request = crate::adapters::rap::SendRequest {
            peer,
            author: LocalAuthor::Writer,
            thread,
            intent,
            mode,
            body,
        };
        match link.submit_request(request).await {
            Ok(submitted) => PeerOwnerOutcome::Submitted {
                attempt: submitted.attempt.as_str().to_owned(),
                thread: submitted.thread.as_str().to_owned(),
                message: submitted.message.as_str().to_owned(),
            },
            Err(crate::domain::ports::conversation_delivery::SubmitError::NotSent(reason)) => {
                refuse(send::receipt_text(
                    alias,
                    &DeliveryReceipt::NotSent(reason),
                    false,
                ))
            }
        }
    }

    /// Body-free events of one attempt, waiting up to `wait_ms` for news.
    async fn observe(&self, attempt: &str, after: u32, wait_ms: u64) -> PeerOwnerOutcome {
        use crate::domain::models::conversation_delivery::AttemptId;
        let unknown = || PeerOwnerOutcome::Refused {
            reason: "The daemon holds no such conversation attempt.".to_owned(),
        };
        let Some(link) = &self.conversation else {
            return PeerOwnerOutcome::Refused {
                reason: send::not_enabled_text(),
            };
        };
        let Ok(attempt) = AttemptId::parse(attempt) else {
            return unknown();
        };
        let wait = std::time::Duration::from_millis(wait_ms.min(OWNER_MAX_OBSERVE_MS));
        match link.observe(&attempt, after as usize, wait).await {
            Some(observation) => PeerOwnerOutcome::Events { observation },
            None => unknown(),
        }
    }

    /// Where this alias is reached, from the files on disk right now.
    async fn resolve(&self, alias: &str) -> Result<(PeerId, PeerAddress), ping::PingRefusal> {
        let workspace = self.workspace.clone();
        let alias = alias.to_owned();
        tokio::task::spawn_blocking(move || {
            let config_path = workspace_p2p_config_path(&workspace);
            resolve_ping_target(&workspace, &config_path, &alias)
                .map(|(peer, address, _relay)| (peer, address))
        })
        .await
        .unwrap_or_else(|error| {
            Err(ping::PingRefusal::LocalFault {
                reason: error.to_string(),
            })
        })
    }

    /// Whether the saved routes carry a confirmed pairing's route for `alias`.
    async fn has_paired_route(&self, alias: &str) -> bool {
        let reach = crate::infrastructure::paths::workspace_p2p_reach_path(&self.workspace);
        let alias = alias.to_owned();
        tokio::task::spawn_blocking(move || {
            crate::adapters::p2p_reach::owner_routing(&reach, &alias, true)
                == crate::adapters::p2p_reach::OwnerRouting::Owner
        })
        .await
        .unwrap_or(false)
    }

    /// Whether the roster admits `peer` right now.
    async fn still_admitted(&self, peer: &PeerId) -> bool {
        let workspace = self.workspace.clone();
        let peer = peer.clone();
        tokio::task::spawn_blocking(move || {
            crate::adapters::p2p_config::peer_dial_verdict_from_workspace(&workspace, &peer)
                == crate::domain::services::peer_dial::PeerDialVerdict::Admit
        })
        .await
        .unwrap_or(true)
    }

    /// Persisted route to live route: stage it unless this transport already holds
    /// one for the peer (`force` re-stages after a change on disk).
    async fn ensure_route(
        &self,
        peer: &PeerId,
        address: &PeerAddress,
        force: bool,
    ) -> Result<(), crate::domain::ports::PeerTransportError> {
        if force || !self.transport.has_route(peer) {
            self.transport.stage_route(peer, address).await?;
        }
        Ok(())
    }

    async fn probe(&self, alias: &str) -> PeerOwnerOutcome {
        use crate::adapters::cli::peer::probe::{ProbeReport, probe_refusal_text, probe_text};
        use crate::adapters::iroh::ProbeFailure;

        let reconcile = self.reconcile.lock().await;
        let (peer, address) = match self.resolve(alias).await {
            Ok(target) => target,
            Err(refusal) => {
                return PeerOwnerOutcome::Refused {
                    reason: probe_refusal_text(alias, &refusal),
                };
            }
        };
        if let Err(error) = self.ensure_route(&peer, &address, false).await {
            let report = ProbeReport::Unreachable {
                reason: error.to_string(),
            };
            return PeerOwnerOutcome::Rendered {
                text: probe_text(alias, &report),
                failed: true,
            };
        }
        drop(reconcile);
        // A paired peer is reached over the relay the pairing agreed, and a probe
        // proves reach through that relay or nothing: a direct path or another relay
        // is reported as exactly that. An ordinary peer keeps the ordinary report.
        let paired = {
            let reach = crate::infrastructure::paths::workspace_p2p_reach_path(&self.workspace);
            let alias = alias.to_owned();
            tokio::task::spawn_blocking(move || {
                crate::adapters::p2p_reach::owner_routing(&reach, &alias, true)
                    == crate::adapters::p2p_reach::OwnerRouting::Owner
            })
            .await
            .unwrap_or(false)
        };
        let agreed = self.transport.route_relays(&peer);
        let report = match self.transport.probe(&peer).await {
            Ok(outcome) => {
                let on_agreed_relay = matches!(
                    &outcome.path,
                    crate::domain::models::PathObservation::Relayed { host } if agreed.contains(host)
                );
                if !paired || on_agreed_relay {
                    ProbeReport::Reached {
                        rtt_ms: outcome.rtt.as_millis(),
                        path: outcome.path,
                    }
                } else {
                    ProbeReport::OffRoute {
                        expected: agreed.join(", "),
                        path: outcome.path,
                    }
                }
            }
            Err(ProbeFailure::NotAdmitted) => ProbeReport::NotAdmitted,
            Err(ProbeFailure::Busy) => ProbeReport::Busy,
            Err(ProbeFailure::Outstanding) => ProbeReport::Outstanding,
            Err(ProbeFailure::NoReply) => ProbeReport::NoReply,
            Err(ProbeFailure::Mismatch) => ProbeReport::Mismatch,
            Err(ProbeFailure::Unreachable(reason)) => ProbeReport::Unreachable { reason },
        };
        PeerOwnerOutcome::Rendered {
            text: probe_text(alias, &report),
            failed: report.failed(),
        }
    }

    async fn ping(&self, alias: &str, count: u32, interval_ms: u64) -> PeerOwnerOutcome {
        if count == 0 || count > OWNER_MAX_PING_COUNT || interval_ms > OWNER_MAX_INTERVAL_MS {
            return PeerOwnerOutcome::Refused {
                reason: format!(
                    "The transport owner sends 1 to {OWNER_MAX_PING_COUNT} frames, at most \
                     {} seconds apart. Nothing was sent.",
                    OWNER_MAX_INTERVAL_MS / 1000
                ),
            };
        }
        let reconcile = self.reconcile.lock().await;
        let (peer, address) = match self.resolve(alias).await {
            Ok(target) => target,
            Err(refusal) => {
                return PeerOwnerOutcome::Refused {
                    reason: rows::ping_refusal_text(alias, &refusal),
                };
            }
        };
        if let Err(error) = self.ensure_route(&peer, &address, false).await {
            return PeerOwnerOutcome::Refused {
                reason: rows::ping_refusal_text(
                    alias,
                    &ping::PingRefusal::DialFailed {
                        reason: error.to_string(),
                    },
                ),
            };
        }
        drop(reconcile);
        let mut written = Vec::new();
        let result = send_ping_over(
            &self.transport,
            &self.signer,
            false,
            &self.workspace,
            alias,
            &peer,
            count,
            std::time::Duration::from_millis(interval_ms),
            &mut written,
        )
        .await;
        PeerOwnerOutcome::Rendered {
            text: String::from_utf8_lossy(&written).into_owned(),
            failed: result.is_err(),
        }
    }
}

#[cfg(all(unix, feature = "p2p"))]
#[async_trait::async_trait]
impl crate::adapters::daemon::server::PeerOwnerPort for TransportOwner {
    fn principal(&self) -> Option<PeerId> {
        Some(self.signer.identity().peer_id.clone())
    }

    async fn handle(&self, request: PeerOwnerRequest) -> PeerOwnerOutcome {
        let pool = match request {
            PeerOwnerRequest::Probe { .. }
            | PeerOwnerRequest::Ping { .. }
            | PeerOwnerRequest::Converse { .. } => &self.slots,
            PeerOwnerRequest::Observe { .. } => &self.observers,
            PeerOwnerRequest::StageRoute { .. } | PeerOwnerRequest::RemoveRoute { .. } => {
                &self.control
            }
        };
        let Ok(_slot) = pool.try_acquire() else {
            return PeerOwnerOutcome::Refused {
                reason: "The transport owner is busy with other requests. Nothing was sent; try \
                         again in a moment."
                    .to_owned(),
            };
        };
        match request {
            PeerOwnerRequest::Probe { alias } => self.probe(&alias).await,
            PeerOwnerRequest::Ping {
                alias,
                count,
                interval_ms,
            } => self.ping(&alias, count, interval_ms).await,
            PeerOwnerRequest::Converse {
                alias,
                mode,
                intent,
                thread,
                body,
            } => {
                self.converse(&alias, mode, intent, thread, body.into_inner())
                    .await
            }
            PeerOwnerRequest::Observe {
                attempt,
                after,
                wait_ms,
            } => self.observe(&attempt, after, wait_ms).await,
            PeerOwnerRequest::StageRoute { alias } => {
                let _reconcile = self.reconcile.lock().await;
                match self.resolve(&alias).await {
                    // Only a durable grant is reconciled: an alias with no confirmed
                    // pairing route is not a thing this request can stage.
                    Ok(_) if !self.has_paired_route(&alias).await => PeerOwnerOutcome::Refused {
                        reason: format!(
                            "{alias} has no confirmed pairing route on file; nothing was staged."
                        ),
                    },
                    Ok((peer, address)) => match self.ensure_route(&peer, &address, true).await {
                        Ok(()) => {
                            // A host that has just paired answers probes from here on
                            // (once; a second install is a no-op).
                            self.transport.set_probe_gate(std::sync::Arc::new(
                                crate::adapters::iroh::WorkspaceProbeGate::new(
                                    self.workspace.clone(),
                                ),
                            ));
                            PeerOwnerOutcome::Done
                        }
                        Err(error) => PeerOwnerOutcome::Refused {
                            reason: format!("The route for {alias} could not be staged ({error})."),
                        },
                    },
                    Err(refusal) => PeerOwnerOutcome::Refused {
                        reason: rows::ping_refusal_text(&alias, &refusal),
                    },
                }
            }
            PeerOwnerRequest::RemoveRoute { peer } => {
                let _reconcile = self.reconcile.lock().await;
                match PeerId::parse(&peer) {
                    Ok(peer) if self.still_admitted(&peer).await => PeerOwnerOutcome::Refused {
                        reason: "That peer is still pinned; a route is withdrawn only after its \
                             revoke."
                            .to_owned(),
                    },
                    Ok(peer) => {
                        self.transport.remove_route(&peer).await;
                        // The 26.2 revoke event, as this daemon sees it: pending
                        // conversation work from or for the peer is refused now.
                        if let Some(link) = &self.conversation {
                            link.peer_revoked(&peer);
                        }
                        PeerOwnerOutcome::Done
                    }
                    Err(_) => PeerOwnerOutcome::Refused {
                        reason: "That is not a peer identity.".to_owned(),
                    },
                }
            }
        }
    }
}

/// `peer share` on the CLI: forward the operator's share act to the running
/// daemon (Story 18.4a, FR150; code-review D3).
///
/// ⚑ **The daemon is the producer, not this process.** The daemon holds the
/// one Topic store the context provider reads and the one bound transport the
/// host identity listens on. A CLI-side endpoint would sign with the same
/// identity key over a second connection — forking the receiver's feed against
/// the daemon's — and its fresh store would be dropped at exit, so this host
/// would never retain its own log (the pre-review shape, which also computed
/// the advertised head over a fabricated header and false-fired
/// `PeerEquivocated` on every receiver: P1/P2).
///
/// Every refusal still happens before anything is dialed: the daemon resolves
/// the alias, the artifact and the listener before any peer socket exists.
async fn run_cli_share(
    workspace: &std::path::Path,
    _config_path: &std::path::Path,
    alias: &str,
    artifact_id: &str,
    topic: &str,
    summary: Option<&str>,
    out: &mut impl std::io::Write,
) -> anyhow::Result<()> {
    use crate::adapters::cli::peer::share::{
        ShareRefusal, share_refusal_text, share_sent_text, validate_summary,
    };
    use crate::adapters::daemon::attach_client::{OneShotAttachError, attach_one_shot_writer};
    use crate::adapters::daemon::protocol::{
        ClientFrame, DaemonFrame, PeerShareOutcome, read_frame, write_frame,
    };

    let refuse = |out: &mut dyn std::io::Write, refusal: ShareRefusal| -> anyhow::Result<()> {
        writeln!(out, "{}", share_refusal_text(alias, &refusal))?;
        anyhow::bail!("peer share refused before anything was sent")
    };

    // The one client-side validation: the summary. Everything else resolves
    // daemon-side, against the one p2p.json and the one room the daemon reads.
    if let Some(text) = summary
        && let Err(refusal) = validate_summary(text)
    {
        return refuse(out, refusal);
    }

    let (mut reader, mut writer) = match attach_one_shot_writer(workspace).await {
        Ok(connection) => connection,
        Err(OneShotAttachError::NoDaemon) => return refuse(out, ShareRefusal::DaemonUnavailable),
        Err(OneShotAttachError::WriterHeld) => {
            return refuse(
                out,
                ShareRefusal::LocalFault {
                    reason: OneShotAttachError::WriterHeld.to_string(),
                },
            );
        }
        Err(error) => anyhow::bail!("{error}"),
    };
    write_frame(
        &mut writer,
        &ClientFrame::PeerShare {
            alias: alias.to_owned(),
            artifact: artifact_id.to_owned(),
            topic: topic.to_owned(),
            summary: summary.map(str::to_owned),
        },
    )
    .await?;
    // Event frames may stream while the share resolves; the answer is the
    // first PeerShareResult (or a protocol Error).
    loop {
        match read_frame::<_, DaemonFrame>(&mut reader).await? {
            Some(DaemonFrame::PeerShareResult { outcome }) => match outcome {
                PeerShareOutcome::Advertised => {
                    writeln!(out, "{}", share_sent_text(alias, topic, artifact_id))?;
                    return Ok(());
                }
                PeerShareOutcome::Refused { reason } => {
                    writeln!(out, "{reason}")?;
                    anyhow::bail!("peer share refused before anything was sent");
                }
            },
            // Asynchronous local operations are not the requested share result.
            Some(
                DaemonFrame::Event(_)
                | DaemonFrame::ToolEventWithheld { .. }
                | DaemonFrame::ApprovalRequest { .. }
                | DaemonFrame::ApprovalInputChunk { .. }
                | DaemonFrame::ApprovalInputComplete { .. }
                | DaemonFrame::ApprovalClosed { .. }
                | DaemonFrame::ApprovalRefused { .. }
                | DaemonFrame::PeerRowOperation(_)
                | DaemonFrame::RecipientActionResult { .. }
                | DaemonFrame::RecipientContextState { .. },
            ) => {
                continue;
            }
            Some(DaemonFrame::FrameTooLarge { frame, bytes }) => {
                writeln!(
                    out,
                    "{}",
                    crate::adapters::daemon::protocol::frame_too_large_notice(&frame, bytes)
                )?;
            }
            Some(DaemonFrame::Error(error)) => {
                return refuse(
                    out,
                    ShareRefusal::LocalFault {
                        reason: error.to_string(),
                    },
                );
            }
            Some(other) => anyhow::bail!("unexpected daemon frame while sharing: {other:?}"),
            None => anyhow::bail!("the daemon closed the connection mid-share"),
        }
    }
}

/// Look one artifact up in this workspace's room projection.
pub(crate) async fn resolve_shared_artifact(
    workspace: &std::path::Path,
    artifact_id: &str,
) -> anyhow::Result<Option<crate::domain::models::EvidenceArtifact>> {
    let journal =
        crate::infrastructure::subagent::node_journal::NodeJournal::open_workspace(workspace)
            .await?;
    // The **same** host-id derivation every other room read uses. ⛔ Not a
    // second one: `project_for_host` derives host-bound availability from it,
    // and two derivations would disagree about which artifacts live here.
    let host_id = crate::infrastructure::subagent::current_host_id(workspace);
    let room = journal.project_room(&host_id).await?;
    Ok(room
        .artifacts()
        .iter()
        .find(|(id, _)| id.as_str() == artifact_id)
        .map(|(_, artifact)| artifact.clone()))
}

/// Send `count` signed frames to one peer on **one** connection.
///
/// # Durable-first, on every path
///
/// Each attempt appends its own frame-attempt event carrying the **real** verdict
/// before any operator output. A journal-append failure prints no success line:
/// a claim with no record is the failure mode this whole surface exists to avoid.
///
/// # The feed position is learned, never remembered (D9)
///
/// The position lives in this function for the life of this process. It starts
/// optimistically at sequence 1 with an empty predecessor — which is exactly what
/// a receiver with no feed for this sender demands — and on a feed-position
/// refusal it retries **once** at the position the receiver named, after
/// validating it. ⛔ There is no cursor file, no cross-process lock and no second
/// feed authority to fork against, and a second guided retry per destination is a
/// refusal rather than a loop: a hostile or buggy receiver must not be able to
/// spin the sender.
#[cfg(feature = "p2p")]
#[allow(clippy::too_many_arguments)]
async fn send_ping_frames(
    workspace: &std::path::Path,
    alias: &str,
    peer_id: &PeerId,
    address: PeerAddress,
    relay: &crate::domain::models::RelayMode,
    count: u32,
    interval: std::time::Duration,
    out: &mut impl std::io::Write,
) -> anyhow::Result<()> {
    use crate::adapters::rap::IdentityKeyStore;

    // D6 — the **host** identity key, not a fresh one. The receiver pins that
    // key, so a new key is refused as a stranger. A second endpoint may bind the
    // same key on its own ephemeral socket, which is why this works while the
    // daemon's own transport stays owned by the listener task.
    let signer =
        match IdentityKeyStore::new(crate::infrastructure::paths::data_dir()?).load_or_generate() {
            Ok(signer) => signer,
            Err(error) => {
                writeln!(
                    out,
                    "{}",
                    rows::ping_refusal_text(
                        alias,
                        &ping::PingRefusal::LocalFault {
                            reason: error.to_string()
                        }
                    )
                )?;
                anyhow::bail!("peer ping could not load this host's identity key");
            }
        };
    // ⚑ The **same** relay mode the daemon listener composes. A mode honoured
    // in one production bind and not the other is a host whose ping takes a
    // path its own listener would refuse.
    let transport = match crate::adapters::iroh::IrohPeerTransport::bind(
        signer.transport_secret_key_bytes(),
        std::collections::HashMap::from([(peer_id.clone(), address)]),
        relay,
    )
    .await
    {
        Ok(transport) => transport,
        Err(error) => {
            writeln!(
                out,
                "{}",
                rows::ping_refusal_text(
                    alias,
                    &ping::PingRefusal::LocalFault {
                        reason: error.to_string()
                    }
                )
            )?;
            anyhow::bail!("peer ping could not bind a client endpoint");
        }
    };

    send_ping_over(
        &transport, &signer, true, workspace, alias, peer_id, count, interval, out,
    )
    .await
}

/// Send the ping frames over a transport that is already bound.
///
/// Two callers share it so the words and the journal rows are the same either way:
/// the CLI's own ephemeral endpoint (`own_transport`, shut down here when done) and
/// the running transport owner, which keeps its transport and therefore its routes
/// and warm connections.
#[cfg(feature = "p2p")]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_ping_over(
    transport: &crate::adapters::iroh::IrohPeerTransport,
    signer: &crate::adapters::rap::AgentSigner,
    own_transport: bool,
    workspace: &std::path::Path,
    alias: &str,
    peer_id: &PeerId,
    count: u32,
    interval: std::time::Duration,
    out: &mut impl std::io::Write,
) -> anyhow::Result<()> {
    use crate::adapters::rap::entry_hash;
    use crate::domain::models::{
        AgentId, CorrelationId, FeedPosition, FrameOutcome, MessageKind, PeerFrameAttemptOutcome,
    };
    use crate::domain::ports::PeerTransport;

    let local = signer.identity().peer_id.clone();
    let sender = AgentId::from_peer_path(&ping::ping_sender_path(&local))
        .map_err(|error| anyhow::anyhow!("could not derive the ping sender: {error}"))?;
    let recipient = AgentId::from_peer_path(&ping::ping_recipient_path(&local))
        .map_err(|error| anyhow::anyhow!("could not derive the ping recipient: {error}"))?;

    if let Err(error) = transport.dial(peer_id).await {
        if own_transport {
            let _ = transport.shutdown().await;
        }
        // Durable even here: an attempt that never reached the wire is still an
        // attempt, and the journal is what an operator reads afterwards. The
        // correlation is minted per attempt, as it is for frames — one shared
        // id would make distinct dial failures indistinguishable.
        let dial_correlation = format!(
            "peer-ping-dial-{}-{}",
            std::process::id(),
            crate::domain::clock::Clock::wall_now_ms(&crate::domain::clock::SystemClock::default(),)
        );
        journal_frame_attempt(
            workspace,
            peer_id,
            &dial_correlation,
            0,
            PeerFrameAttemptOutcome::SendFailed,
            None,
        )
        .await?;
        writeln!(
            out,
            "{}",
            rows::ping_refusal_text(
                alias,
                &ping::PingRefusal::DialFailed {
                    reason: error.to_string()
                }
            )
        )?;
        anyhow::bail!("peer ping could not dial");
    }

    // For a batch the transport owner runs, the grant it started under is
    // re-judged before every later frame: a revoke, a removed route or a replaced
    // one ends the batch there. (A CLI's own endpoint lives and dies with its call.)
    let route_at_start = transport.route_generation(peer_id);
    let mut position = FeedPosition::start();
    let mut guided_retry_spent = false;
    let mut accepted = 0u32;
    let mut transmitted = 0u32;
    let mut stop: Option<String> = None;
    let mut observed_paths: Vec<crate::domain::models::PathObservation> = Vec::new();

    'frames: for frame_index in 1..=count {
        if frame_index > 1 && !interval.is_zero() {
            tokio::time::sleep(interval).await;
        }
        for attempt in 1..=2u32 {
            let now_ms = crate::domain::clock::Clock::wall_now_ms(
                &crate::domain::clock::SystemClock::default(),
            );
            // Unique per frame **and** per attempt: reusing one nonce across a
            // `--count` run would have the receiver refuse the second frame as
            // its own nonce replay.
            let correlation = format!(
                "peer-ping-{}-{now_ms}-{frame_index}-{attempt}",
                std::process::id()
            );
            let envelope = signer
                .sign(
                    sender.clone(),
                    recipient.clone(),
                    CorrelationId::new(&correlation),
                    MessageKind::PeerMessage,
                    String::new(),
                    position.next_sequence,
                    now_ms.saturating_add(ping::PING_TTL_MS),
                    correlation.clone(),
                    position.prev_hash.clone(),
                    serde_json::Value::String(ping::PING_BODY.to_owned()),
                )
                .map_err(|error| anyhow::anyhow!("could not sign the ping frame: {error}"))?;
            let header_hash = entry_hash(&envelope.header)
                .map_err(|error| anyhow::anyhow!("could not hash the ping frame: {error}"))?;
            let sequence = envelope.header.sequence;
            let bytes = serde_json::to_vec(&envelope)
                .map(|body| body.len())
                .unwrap_or(0);

            // Re-judged before EVERY transmission, a guided retry included: the pin
            // and the route generation this batch started under must still hold.
            if !own_transport
                && !batch_still_trusted(transport, workspace, peer_id, route_at_start).await
            {
                stop = Some(rows::ping_partial_text(
                    alias,
                    peer_id,
                    accepted,
                    count,
                    frame_index.saturating_sub(1),
                    "the pairing was revoked or its route changed, so nothing further was sent",
                ));
                break 'frames;
            }
            // From here until its record is written the frame may be on the wire. If
            // this request is cancelled in that window (the client left, the time
            // limit hit) the guard records it as an attempt of unknown outcome.
            let mut unrecorded = SentButUnrecorded::new({
                let (workspace, peer, correlation) = (
                    workspace.to_path_buf(),
                    peer_id.clone(),
                    correlation.clone(),
                );
                move || {
                    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                        runtime.spawn(async move {
                            let _ = journal_frame_attempt(
                                &workspace,
                                &peer,
                                &correlation,
                                bytes,
                                PeerFrameAttemptOutcome::OutcomeUnknown,
                                None,
                            )
                            .await;
                        });
                    }
                }
            });
            let result = transport.send_to(peer_id, envelope).await;
            transmitted += 1;
            let (outcome, refusal) = match &result {
                Ok(verdict) => match verdict.outcome() {
                    FrameOutcome::Accepted => (PeerFrameAttemptOutcome::Accepted, None),
                    FrameOutcome::Refused(class) => (PeerFrameAttemptOutcome::Refused, Some(class)),
                    FrameOutcome::Unanswered => (PeerFrameAttemptOutcome::OutcomeUnknown, None),
                },
                Err(_) => (PeerFrameAttemptOutcome::SendFailed, None),
            };
            // ⚑ One claim per verdict, recorded as the verdict arrives (AC5).
            // `path()` is `None` on every unanswered frame and cannot be made
            // anything else, so nothing here can put a path sentence under
            // *"the peer did not answer"*.
            if let Ok(verdict) = &result
                && let Some(path) = verdict.path()
            {
                observed_paths.push(path.clone());
            }
            let journaled =
                journal_frame_attempt(workspace, peer_id, &correlation, bytes, outcome, refusal)
                    .await;
            unrecorded.disarm();
            if let Err(error) = journaled {
                if own_transport {
                    let _ = transport.shutdown().await;
                }
                return Err(error);
            }

            match result {
                Ok(verdict) if verdict.outcome().is_accepted() => {
                    accepted += 1;
                    position = FeedPosition::advanced(sequence, header_hash);
                    continue 'frames;
                }
                Ok(verdict) => {
                    if !guided_retry_spent && attempt == 1 {
                        if let Some(next) = verdict.guided_retry(&position) {
                            guided_retry_spent = true;
                            position = next;
                            continue;
                        }
                    }
                    stop = Some(if count == 1 {
                        rows::ping_single_text(alias, peer_id, verdict.outcome())
                    } else {
                        let reason = match verdict.outcome() {
                            FrameOutcome::Refused(class) => {
                                crate::domain::services::transparency::frame_refusal_label(class)
                            }
                            _ => "the peer did not answer, so the outcome is unknown",
                        };
                        rows::ping_partial_text(
                            alias,
                            peer_id,
                            accepted,
                            count,
                            frame_index,
                            reason,
                        )
                    });
                    break 'frames;
                }
                Err(error) => {
                    stop = Some(if count == 1 {
                        rows::ping_refusal_text(
                            alias,
                            &ping::PingRefusal::DialFailed {
                                reason: error.to_string(),
                            },
                        )
                    } else {
                        rows::ping_partial_text(
                            alias,
                            peer_id,
                            accepted,
                            count,
                            frame_index,
                            &error.to_string(),
                        )
                    });
                    break 'frames;
                }
            }
        }
    }

    if own_transport {
        let _ = transport.shutdown().await;
    }
    let retry_clause = rows::ping_retry_clause(count, transmitted);
    let (line, complete) = match stop {
        Some(line) => (line, false),
        None if count == 1 => (
            rows::ping_single_text(alias, peer_id, FrameOutcome::Accepted),
            true,
        ),
        None => (rows::ping_multi_text(alias, peer_id, count), true),
    };
    writeln!(out, "{line}{retry_clause}")?;
    // ⚑ A separate line per verdict, ⛔ never folded into the pinned summary
    // sentence above. `--count 3` yields three verdicts and therefore up to
    // three claims: iroh holepunches **after** connecting, so one run can
    // genuinely migrate relay→direct mid-flight and one claim would describe
    // whichever side of that migration it happened to be asked on.
    for path in &observed_paths {
        writeln!(out, "{}", rows::ping_path_text(path))?;
    }
    if !complete {
        anyhow::bail!("peer ping did not complete every frame");
    }
    Ok(())
}

/// Runs its action if dropped while armed: a frame that may be on the wire whose
/// record was not written because the request was cancelled first.
#[cfg(feature = "p2p")]
struct SentButUnrecorded(Option<Box<dyn FnOnce() + Send>>);

#[cfg(feature = "p2p")]
impl SentButUnrecorded {
    fn new(on_cancel: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Box::new(on_cancel)))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

#[cfg(feature = "p2p")]
impl Drop for SentButUnrecorded {
    fn drop(&mut self) {
        if let Some(action) = self.0.take() {
            action();
        }
    }
}

/// Whether a batch the transport owner is running may send its next frame: the
/// peer is still pinned right now and the route it started under is still the
/// current one.
#[cfg(feature = "p2p")]
async fn batch_still_trusted(
    transport: &crate::adapters::iroh::IrohPeerTransport,
    workspace: &std::path::Path,
    peer: &PeerId,
    route_at_start: Option<u64>,
) -> bool {
    let (workspace, presented) = (workspace.to_path_buf(), peer.clone());
    let admitted = tokio::task::spawn_blocking(move || {
        crate::adapters::p2p_config::peer_dial_verdict_from_workspace(&workspace, &presented)
            == crate::domain::services::peer_dial::PeerDialVerdict::Admit
    })
    .await
    .unwrap_or(false);
    admitted && route_at_start.is_some() && transport.route_generation(peer) == route_at_start
}

/// Append the outbound frame-attempt record (D10).
///
/// ⛔ Never emitted before the outcome is known, and never with `Accepted` unless
/// a verdict said so.
async fn journal_frame_attempt(
    workspace: &std::path::Path,
    peer: &PeerId,
    correlation: &str,
    bytes: usize,
    outcome: crate::domain::models::PeerFrameAttemptOutcome,
    refusal: Option<crate::domain::models::FrameRefusal>,
) -> anyhow::Result<()> {
    let event = RoomEvent::PeerFrameAttempted {
        peer: peer.clone(),
        correlation: correlation.to_owned(),
        bytes,
        outcome,
        refusal,
    };
    append_room_event(workspace, &event).await.map_err(|error| {
        anyhow::anyhow!(
            "the frame was sent but its durable record could not be written ({error}); refusing \
             to report an outcome that is not recorded"
        )
    })
}

/// What an effectful `peer` step produced: one operator-facing block, and
/// whether the step failed.
pub(crate) struct PeerOutcome {
    pub(crate) text: String,
    pub(crate) failed: bool,
    /// Present only when a durable record was appended, so the caller can emit
    /// it on the bus. ⛔ Never emitted before the append succeeds.
    pub(crate) event: Option<RoomEvent>,
}

/// Journal a pin, then write the allowlist. Durable-first.
pub(crate) async fn record_pin(
    workspace: &std::path::Path,
    config_path: &std::path::Path,
    alias: &str,
    key: &PinnedKey,
    peer_id: &PeerId,
) -> PeerOutcome {
    let current = load_workspace_p2p_config(config_path);
    match peer_import_verdict(alias, key, &current) {
        PeerImportVerdict::Pin => {}
        PeerImportVerdict::AlreadyPinned => {
            return PeerOutcome {
                text: rows::nothing_changed_text("This key is already pinned", alias),
                failed: false,
                event: None,
            };
        }
        PeerImportVerdict::AlreadyPinnedAs { alias } => {
            return PeerOutcome {
                text: add::AddRefusal::AlreadyPinnedAs { alias }.message(),
                failed: true,
                event: None,
            };
        }
        PeerImportVerdict::InvalidAlias => {
            return PeerOutcome {
                text: add::AddRefusal::InvalidAlias.message(),
                failed: true,
                event: None,
            };
        }
        PeerImportVerdict::KeyMismatch { on_file } => {
            return record_key_mismatch(workspace, alias, &on_file, peer_id).await;
        }
        PeerImportVerdict::RefuseUnreadable { reason } => {
            return PeerOutcome {
                text: add::AddRefusal::Unreadable { reason }.message(),
                failed: true,
                event: None,
            };
        }
    }
    let event = RoomEvent::PeerAdmissionRecorded {
        alias: alias.to_owned(),
        peer: Some(peer_id.clone()),
        outcome: PeerAdmissionOutcome::Pinned,
    };
    if let Err(error) = append_room_event(workspace, &event).await {
        return PeerOutcome {
            text: format!(
                "Refusing to pin: the durable record could not be written ({error}). Nothing \
                 was changed — the allowlist is untouched."
            ),
            failed: true,
            event: None,
        };
    }
    if let Err(error) = pin_manually(workspace, config_path, alias, key) {
        return PeerOutcome {
            text: format!(
                "The pin was recorded but .rustain/p2p.json could not be updated ({error}). \
                 This peer is NOT admitted. Nothing else was changed; re-run once the file is \
                 writable."
            ),
            failed: true,
            event: Some(event),
        };
    }
    PeerOutcome {
        text: add::pinned_text(alias, peer_id),
        failed: false,
        event: Some(event),
    }
}

/// The operator's own pin. In a workspace that has paired it runs under the roster
/// lock after every owed revoke is settled, so a revoke interrupted before its
/// bookkeeping can never erase the pin the operator adds next.
fn pin_manually(
    workspace: &std::path::Path,
    config_path: &std::path::Path,
    alias: &str,
    key: &PinnedKey,
) -> Result<(), String> {
    let journal = PairJournal::for_workspace(workspace);
    if journal.exists() {
        journal
            .pin_after_owed_revokes(alias, key)
            .map_err(|error| error.to_string())
    } else {
        pin_peer_in_workspace_config(config_path, alias, key)
    }
}

/// Journal a refused import and render the alarm. ⛔ Writes no allowlist entry
/// and binds no key.
pub(crate) async fn record_key_mismatch(
    workspace: &std::path::Path,
    alias: &str,
    on_file: &PinnedKey,
    offered_id: &PeerId,
) -> PeerOutcome {
    let on_file_id = on_file.peer_id().ok();
    let block = match on_file_id.as_ref() {
        Some(on_file_id) => rows::key_mismatch_text(alias, on_file_id, offered_id),
        // The pinned key is present but does not derive an identity, which means
        // the file is not in a state this surface may compare against.
        None => format!(
            "Key mismatch — {alias}\n\nThe key pinned for this peer could not be read as a \
             key, so it cannot be compared with the one this ticket offers. Nothing was \
             changed. Fix .rustain/p2p.json first.",
            alias = rows::sanitize_for_terminal(alias)
        ),
    };
    let event = RoomEvent::PeerAdmissionRecorded {
        alias: alias.to_owned(),
        peer: on_file_id,
        outcome: PeerAdmissionOutcome::ImportRefused,
    };
    if let Err(error) = append_room_event(workspace, &event).await {
        return PeerOutcome {
            text: format!(
                "{block}\n\n(The refusal itself could not be recorded durably: {error}. The \
                 prior pin still stands and nothing was changed.)"
            ),
            failed: true,
            event: None,
        };
    }
    PeerOutcome {
        text: block,
        failed: true,
        event: Some(event),
    }
}

/// Journal a revocation, then remove the entry. Durable-first.
///
/// In a workspace that has paired, the removal is one locked journal transaction
/// ([`PairJournal::revoke`]): the target is resolved against the roster **as it is
/// under the lock** (never a snapshot taken before it), the fence is durable before
/// anything is removed, and the pin and the pairing's saved route go together. A
/// workspace that never paired takes the original path, byte for byte.
pub(crate) async fn revoke_peer(
    workspace: &std::path::Path,
    config_path: &std::path::Path,
    target: &str,
) -> PeerOutcome {
    let config = load_workspace_p2p_config(config_path);
    let journal = PairJournal::for_workspace(workspace);
    let verdict = peer_revoke_verdict(target, &config);
    if let PeerRevokeVerdict::RefuseUnreadable { reason } = &verdict {
        return PeerOutcome {
            text: revoke::unreadable_text(reason),
            failed: true,
            event: None,
        };
    }
    // Durable-first: the record precedes the removal it describes.
    let mut event = None;
    if let PeerRevokeVerdict::Remove { alias, peer_id } = &verdict {
        match record_revocation(workspace, alias, peer_id).await {
            Ok(recorded) => event = Some(recorded),
            Err(text) => {
                return PeerOutcome {
                    text,
                    failed: true,
                    event: None,
                };
            }
        }
    }
    if !journal.exists() {
        return match verdict {
            PeerRevokeVerdict::Remove { alias, peer_id } => {
                if let Err(error) = remove_peer_from_workspace_config(config_path, &alias) {
                    return PeerOutcome {
                        text: format!(
                            "The revocation was recorded but .rustain/p2p.json could not be \
                             updated ({error}). This peer is STILL admitted. Re-run once the \
                             file is writable."
                        ),
                        failed: true,
                        event,
                    };
                }
                PeerOutcome {
                    text: rows::revocation_text(&alias, peer_id.as_ref()),
                    failed: false,
                    event,
                }
            }
            _ => PeerOutcome {
                text: revoke::nothing_recorded_text(target),
                failed: false,
                event: None,
            },
        };
    }
    match journal.revoke(target) {
        Ok(RevokeOutcome::Removed { alias, peer }) => {
            // A pin that appeared after the first look (a crashed commit finished
            // by the recovery of this very revoke's predecessors) is removed too,
            // and is recorded like any other revocation.
            if event.is_none() {
                event = record_revocation(workspace, &alias, &peer).await.ok();
            }
            // The pin is gone, so admission already refuses; now this host's own
            // route and warm connection go too.
            let mut text = rows::revocation_text(&alias, peer.as_ref());
            if let Some(peer) = peer.as_ref()
                && let Some(reason) = drop_owner_route(workspace, peer).await
            {
                text.push_str(&format!(
                    "\nThe running daemon did not drop its live route ({reason}). The peer is \
                     no longer admitted; the route goes at the daemon's next restart."
                ));
            }
            PeerOutcome {
                text,
                failed: false,
                event,
            }
        }
        Ok(RevokeOutcome::NothingRecorded) => PeerOutcome {
            text: revoke::nothing_recorded_text(target),
            failed: false,
            event: None,
        },
        Ok(RevokeOutcome::RosterUnreadable(reason)) => PeerOutcome {
            text: revoke::unreadable_text(&reason),
            failed: true,
            event: None,
        },
        Err(JournalError::Unreadable(error)) => {
            // An unreadable journal never blocks a revoke (removing trust must
            // always be possible); it is said aloud: pairings still waiting stay
            // refused until it is repaired.
            let note = format!(
                "\nPairing state could not be updated ({error}); pairings still waiting stay \
                 refused until it is repaired."
            );
            // The saved route of a pairing goes too: by alias and by endpoint, so a
            // pairing interrupted before its pin existed is covered as well.
            let (route_aliases, route_peer) = match &verdict {
                PeerRevokeVerdict::Remove { alias, peer_id } => {
                    (vec![alias.clone()], peer_id.clone())
                }
                _ => (vec![target.to_owned()], PeerId::parse(target).ok()),
            };
            let route_note = crate::adapters::p2p_reach::clear_paired_reach(
                &workspace_p2p_reach_path(workspace),
                config_path,
                &route_aliases,
                route_peer.as_ref(),
            )
            .err()
            .map(|error| {
                format!("\nThe pairing's saved route could not be removed yet ({error}); it is inert without the pin.")
            })
            .unwrap_or_default();
            let note = format!("{note}{route_note}");
            match verdict {
                PeerRevokeVerdict::Remove { alias, peer_id } => {
                    if let Err(error) = remove_peer_from_workspace_config(config_path, &alias) {
                        return PeerOutcome {
                            text: format!(
                                "The revocation was recorded but .rustain/p2p.json could not be \
                                 updated ({error}). This peer is STILL admitted. Re-run once \
                                 the file is writable."
                            ),
                            failed: true,
                            event,
                        };
                    }
                    PeerOutcome {
                        text: format!("{}{note}", rows::revocation_text(&alias, peer_id.as_ref())),
                        failed: false,
                        event,
                    }
                }
                _ => PeerOutcome {
                    text: format!("{}{note}", revoke::nothing_recorded_text(target)),
                    failed: false,
                    event: None,
                },
            }
        }
        Err(error) => {
            // The fence may be recorded and the removal still owed. Say which
            // half stands, from the roster as it is now.
            let still_pinned = matches!(
                peer_revoke_verdict(target, &load_workspace_p2p_config(config_path)),
                PeerRevokeVerdict::Remove { .. }
            );
            let text = if still_pinned {
                format!(
                    "The revocation was recorded but it could not be completed ({error}). This \
                     peer is STILL admitted. Re-run once the files are writable."
                )
            } else {
                format!(
                    "The peer is no longer admitted, but the saved route of its pairing could \
                     not be removed yet ({error}). It is inert without the pin and will be \
                     removed by the next pairing command; re-run `peer revoke` to retry now."
                )
            };
            PeerOutcome {
                text,
                failed: still_pinned,
                event,
            }
        }
    }
}

/// Append the room-journal record of a revocation.
async fn record_revocation(
    workspace: &std::path::Path,
    alias: &str,
    peer: &Option<PeerId>,
) -> Result<RoomEvent, String> {
    let event = RoomEvent::PeerAdmissionRecorded {
        alias: alias.to_owned(),
        peer: peer.clone(),
        outcome: PeerAdmissionOutcome::Revoked,
    };
    match append_room_event(workspace, &event).await {
        Ok(()) => Ok(event),
        Err(error) => Err(format!(
            "Refusing to revoke: the durable record could not be written ({error}). \
             Nothing was changed — the peer is still admitted."
        )),
    }
}

/// Mint a ticket for this host's local identity, carrying its claimed reach.
///
/// The address comes from the reach store's `self` record, which the daemon
/// writes at listener bind (AC1). With no record the addresses list stays empty
/// and the copy says so — ⛔ it is never filled with a guess, and ⛔ `peer invite`
/// never binds its own endpoint to learn one: a fresh ephemeral bind would name a
/// port nobody is listening on, which is exactly the fabricated fact
/// `UX-DR-PT-04` and `UX-DR-PT-07` forbid.
///
/// ⚠ **Claimed**, and nothing stronger. The ticket is self-signed: the signature
/// proves possession of the key the ticket itself carries and says nothing about
/// who owns those addresses. No surface may describe them as anything more.
fn mint_local_ticket(
    workspace: &std::path::Path,
    ttl_seconds: i64,
    name: Option<String>,
) -> anyhow::Result<PeerTicket> {
    let signer =
        crate::adapters::rap::IdentityKeyStore::new(crate::infrastructure::paths::data_dir()?)
            .load_or_generate()?;
    let not_after = chrono::Utc::now()
        .timestamp()
        .checked_add(ttl_seconds)
        .ok_or_else(|| anyhow::anyhow!("--ttl is longer than this format carries"))?;
    let public_key = signer.identity().public_key.clone();
    // Exactly one bundle, or none (D4). One `EndpointAddr` is one endpoint; two
    // elements would be two endpoints, which this format does not mean.
    let addresses = crate::adapters::p2p_reach::load_workspace_p2p_reach(
        &crate::infrastructure::paths::workspace_p2p_reach_path(workspace),
    )
    .own()
    .map(|reach| vec![reach.address.as_bytes().to_vec()])
    .unwrap_or_default();
    PeerTicket::mint_with(&public_key, addresses, not_after, name, |message| {
        signer.sign_detached(message).0
    })
    .map_err(|error| anyhow::anyhow!("could not mint a ticket: {error}"))
}

async fn append_room_event(workspace: &std::path::Path, event: &RoomEvent) -> Result<(), String> {
    let journal =
        crate::infrastructure::subagent::node_journal::NodeJournal::open_workspace(workspace)
            .await
            .map_err(|error| error.to_string())?;
    journal
        .append_room(event.clone())
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Run one `/peer` sub-verb in the TUI.
///
/// Same cores, same strings, same journal as [`run_cli`]. The only differences
/// are that output lands in `TuiState` and that the confirm is a card rather
/// than a stdin prompt.
pub(crate) async fn peer_command(
    state: &mut TuiState,
    conversation_id: &str,
    cmd_arg: Option<&str>,
    app_state: &AppState,
) {
    use crate::adapters::tui::handlers::peer_command::{self as handler, PeerCommandArgs};

    let command = match handler::parse_peer_command(cmd_arg) {
        Ok(command) => command,
        Err(message) => return handler::show_peer_message(state, message),
    };
    let workspace = app_state.compose_snapshot.workspace_path.clone();
    let config_path = workspace_p2p_config_path(&workspace);
    let relay = relay_state(&workspace);
    match command {
        PeerCommandArgs::List { json } => {
            let mut buffer = Vec::new();
            let rendered = list::render_peer_list(
                &peer_roster(&load_workspace_p2p_config(&config_path)),
                list::listen_flag(&config_path),
                &relay,
                json,
                &mut buffer,
            );
            handler::show_peer_message(state, render_or_error(rendered, buffer));
        }
        PeerCommandArgs::Show { alias } => {
            let mut buffer = Vec::new();
            let config = load_workspace_p2p_config(&config_path);
            let rendered = show::render_peer_show(&alias, &config, &relay, &mut buffer);
            handler::show_peer_message(state, render_or_error(rendered, buffer));
        }
        PeerCommandArgs::Invite { ttl, name } => {
            let ttl_seconds = match ttl.as_deref().map(invite::parse_ttl) {
                Some(Ok(seconds)) => seconds,
                Some(Err(message)) => return handler::show_peer_message(state, message),
                None => invite::DEFAULT_TTL_SECONDS,
            };
            match mint_local_ticket(&workspace, ttl_seconds, name) {
                Ok(ticket) => {
                    let mut buffer = Vec::new();
                    // ⛔ No QR in the chat transcript: the block is not a
                    // terminal-sized canvas and a partial code would not scan.
                    // `rustain peer invite --qr` is where a code can be measured
                    // against the real terminal.
                    let rendered = invite::render_invite(&ticket, None, false, &relay, &mut buffer);
                    handler::show_peer_message(state, render_or_error(rendered, buffer));
                }
                Err(error) => {
                    handler::show_peer_message(state, format!("Could not mint a ticket: {error}"))
                }
            }
        }
        PeerCommandArgs::Revoke { target } => {
            let outcome = revoke_peer(&workspace, &config_path, &target).await;
            emit_and_show(state, app_state, outcome);
        }
        PeerCommandArgs::Add {
            alias,
            ticket,
            allow_local_addresses,
        } => {
            raise_peer_add_confirm(
                state,
                conversation_id,
                app_state,
                &alias,
                &ticket,
                allow_local_addresses,
            )
            .await;
        }
    }
}

/// Decode, decide, and either raise the confirm card or refuse outright.
async fn raise_peer_add_confirm(
    state: &mut TuiState,
    conversation_id: &str,
    app_state: &AppState,
    alias: &str,
    blob: &str,
    allow_local_addresses: bool,
) {
    use crate::adapters::tui::handlers::peer_command as handler;

    if decision_queue::peer_add_pending(state, conversation_id) {
        return handler::show_peer_message(
            state,
            "A peer import is already awaiting your answer.".to_owned(),
        );
    }
    let workspace = app_state.compose_snapshot.workspace_path.clone();
    let config_path = workspace_p2p_config_path(&workspace);
    let now = chrono::Utc::now();
    let ticket = match PeerTicket::decode(blob, now.timestamp()) {
        Ok(ticket) => ticket,
        Err(error) => {
            return handler::show_peer_message(
                state,
                crate::adapters::cli::peer::add::AddRefusal::Ticket(error).message(),
            );
        }
    };
    let offered_id = match ticket.peer_id() {
        Ok(peer_id) => peer_id,
        Err(error) => {
            return handler::show_peer_message(
                state,
                format!("Could not derive the offered peer id: {error}"),
            );
        }
    };
    let config = load_workspace_p2p_config(&config_path);
    // D15 — filter before the card is raised: the operator must be shown what
    // this host would actually dial, and a hostile bundle must never get as far
    // as a keypress.
    let reach = match imported_reach(&ticket.addresses, &offered_id, allow_local_addresses) {
        Ok(reach) => reach,
        Err(refusal) => return handler::show_peer_message(state, refusal.message()),
    };
    match peer_import_verdict(alias, &ticket.offered_key, &config) {
        // Ruling P7 — an already-pinned key whose address changed gets a
        // reach-only refresh card. ⛔ Not a re-pin: the key is not up for
        // decision, and the card says so.
        PeerImportVerdict::AlreadyPinned => {
            let on_file = crate::adapters::p2p_reach::load_workspace_p2p_reach(
                &workspace_p2p_reach_path(&workspace),
            )
            .store()
            .and_then(|store| store.peer(alias))
            .map(|entry| entry.address.clone());
            if reach.is_none() || on_file == reach {
                return handler::show_peer_message(
                    state,
                    rows::nothing_changed_text("This key is already pinned", alias),
                );
            }
            let card = rows::reach_refresh_card_text(alias, &ticket, &offered_id);
            raise_peer_add_card(
                state,
                conversation_id,
                alias,
                ticket,
                offered_id,
                card,
                reach,
                true,
            );
        }
        PeerImportVerdict::AlreadyPinnedAs { alias } => handler::show_peer_message(
            state,
            crate::adapters::cli::peer::add::AddRefusal::AlreadyPinnedAs { alias }.message(),
        ),
        PeerImportVerdict::InvalidAlias => handler::show_peer_message(
            state,
            crate::adapters::cli::peer::add::AddRefusal::InvalidAlias.message(),
        ),
        PeerImportVerdict::RefuseUnreadable { reason } => handler::show_peer_message(
            state,
            crate::adapters::cli::peer::add::AddRefusal::Unreadable { reason }.message(),
        ),
        PeerImportVerdict::KeyMismatch { on_file } => {
            // AC4. ⛔ Never a card: a mismatch presents no choice, so it renders
            // as a never-truncated error block that binds no key at all.
            let outcome = record_key_mismatch(&workspace, alias, &on_file, &offered_id).await;
            if let Some(event) = outcome.event.as_ref() {
                emit_event(app_state, event.clone());
            }
            handler::show_peer_alarm(state, outcome.text);
        }
        PeerImportVerdict::Pin => {
            let card = rows::confirm_card_text(alias, &ticket, &offered_id);
            raise_peer_add_card(
                state,
                conversation_id,
                alias,
                ticket,
                offered_id,
                card,
                reach,
                false,
            );
        }
    }
}

/// Raise the import or reach-refresh decision in the shared queue.
#[allow(clippy::too_many_arguments)]
fn raise_peer_add_card(
    state: &mut TuiState,
    conversation_id: &str,
    alias: &str,
    ticket: PeerTicket,
    peer_id: PeerId,
    card: String,
    reach: Option<PeerAddress>,
    reach_refresh: bool,
) {
    decision_queue::raise_peer_add(
        state,
        PendingPeerAdd {
            conversation_id: conversation_id.to_owned(),
            alias: alias.to_owned(),
            ticket,
            peer_id,
            card,
            reach,
            reach_refresh,
        },
    );
    state.needs_redraw = true;
}

/// Resolve the pending `/peer add` card. `confirm == false` writes nothing.
pub async fn resolve_peer_add(
    state: &mut TuiState,
    pending: Option<PendingPeerAdd>,
    confirm: bool,
    app_state: &AppState,
) {
    use crate::adapters::tui::handlers::peer_command as handler;

    let Some(pending) = pending.filter(|_| confirm) else {
        if !confirm {
            handler::show_peer_message(
                state,
                crate::adapters::cli::peer::add::AddRefusal::Declined.message(),
            );
        }
        return;
    };
    if let Err(error) = pending.ticket.check_expiry(chrono::Utc::now().timestamp()) {
        handler::show_peer_message(
            state,
            crate::adapters::cli::peer::add::AddRefusal::Ticket(error).message(),
        );
        return;
    }
    let workspace = app_state.compose_snapshot.workspace_path.clone();
    let config_path = workspace_p2p_config_path(&workspace);
    if pending.reach_refresh {
        // ⛔ No pin, no admission record: this card only changes where this host
        // dials an already-pinned peer.
        let Some(address) = pending.reach.as_ref() else {
            return handler::show_peer_message(
                state,
                rows::nothing_changed_text("This key is already pinned", &pending.alias),
            );
        };
        match record_peer_reach(
            &workspace_p2p_reach_path(&workspace),
            &config_path,
            &pending.alias,
            &pending.peer_id,
            address,
            chrono::Utc::now().timestamp(),
        ) {
            Ok(()) => handler::show_peer_message(
                state,
                rows::reach_refreshed_text(&pending.alias, &pending.peer_id),
            ),
            Err(error) => handler::show_peer_alarm(
                state,
                format!(
                    "The network address could not be recorded ({error}). Nothing was changed — \
                     the pinned key and the address already on file both stand."
                ),
            ),
        }
        return;
    }
    let outcome = record_pin(
        &workspace,
        &config_path,
        &pending.alias,
        &pending.ticket.offered_key,
        &pending.peer_id,
    )
    .await;
    let pin_failed = outcome.failed;
    emit_and_show(state, app_state, outcome);
    if pin_failed {
        return;
    }
    // AC3 — reach lands only after the pin it belongs to.
    if let Some(problem) = write_imported_reach(
        &workspace,
        &config_path,
        &pending.alias,
        &pending.peer_id,
        pending.reach.as_ref(),
    ) {
        handler::show_peer_alarm(state, problem);
    }
}

fn emit_and_show(state: &mut TuiState, app_state: &AppState, outcome: PeerOutcome) {
    use crate::adapters::tui::handlers::peer_command as handler;

    if let Some(event) = outcome.event.as_ref() {
        emit_event(app_state, event.clone());
    }
    if outcome.failed {
        handler::show_peer_alarm(state, outcome.text);
    } else {
        handler::show_peer_message(state, outcome.text);
    }
}

/// Bus emit, always AFTER a successful durable append (ruling A9).
fn emit_event(app_state: &AppState, event: RoomEvent) {
    let _ = app_state
        .event_bus
        .emit_domain(crate::domain::events::AppEvent::DomainEvent(event.into()));
}

fn render_or_error(rendered: anyhow::Result<()>, buffer: Vec<u8>) -> String {
    match rendered {
        Ok(()) => String::from_utf8_lossy(&buffer).into_owned(),
        Err(error) => format!("Could not render the peer roster: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bind a conversation sender. Test-only until the composition root of slice 6
    /// exists: there is deliberately no way to turn this on in a running daemon.
    /// (Declared here, not beside the owner, so the production text of the file stays
    /// whole for the source ratchets that split at the first `#[cfg(test)]`.)
    #[cfg(all(unix, feature = "p2p"))]
    impl TransportOwner {
        pub(crate) fn with_conversation(
            mut self,
            link: std::sync::Arc<crate::adapters::rap::ConversationLink>,
        ) -> Self {
            self.conversation = Some(link);
            self
        }
    }

    fn test_key(seed: u8) -> PinnedKey {
        let signer = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        PeerTicket::mint(&signer, Vec::new(), i64::MAX, None)
            .expect("ticket")
            .offered_key
    }

    #[tokio::test]
    async fn record_pin_revalidates_the_alias_after_confirmation() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let workspace = tempfile::tempdir().expect("workspace");
            let config_path = workspace_p2p_config_path(workspace.path());
            let on_file = test_key(241);
            let offered = test_key(242);
            pin_peer_in_workspace_config(&config_path, "alice", &on_file).expect("existing pin");

            let outcome = record_pin(
                workspace.path(),
                &config_path,
                "alice",
                &offered,
                &offered.peer_id().expect("peer id"),
            )
            .await;

            assert!(outcome.failed, "a changed pin must not be overwritten");
            assert!(matches!(
                outcome.event,
                Some(RoomEvent::PeerAdmissionRecorded {
                    outcome: PeerAdmissionOutcome::ImportRefused,
                    ..
                })
            ));
            match load_workspace_p2p_config(&config_path) {
                crate::domain::models::P2pConfigState::Present(peers) => {
                    assert_eq!(peers.len(), 1);
                    assert_eq!(peers[0].pinned_identity(), on_file.peer_id().ok());
                }
                other => panic!("existing config must remain readable, got {other:?}"),
            }
        })
        .await
        .expect("the test must finish in bounded time");
    }

    #[tokio::test]
    async fn record_pin_revalidates_identity_alias_uniqueness() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let workspace = tempfile::tempdir().expect("workspace");
            let config_path = workspace_p2p_config_path(workspace.path());
            let key = test_key(243);
            pin_peer_in_workspace_config(&config_path, "alice", &key).expect("existing pin");

            let outcome = record_pin(
                workspace.path(),
                &config_path,
                "bob",
                &key,
                &key.peer_id().expect("peer id"),
            )
            .await;

            assert!(outcome.failed, "one identity must not gain a second alias");
            assert!(
                outcome.event.is_none(),
                "an alias-policy refusal is not journaled"
            );
            assert!(
                outcome.text.contains("already pinned as alice"),
                "{}",
                outcome.text
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    fn key_bytes(seed: u8) -> crate::domain::services::pairing::PublicKey {
        crate::domain::services::pairing::Hex(
            ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
                .verifying_key()
                .to_bytes(),
        )
    }

    fn ceremony(byte: u8) -> crate::domain::services::pairing::CeremonyId {
        crate::domain::services::pairing::Hex([byte; 16])
    }

    /// AC8 `revoke_precedes_late_finalizer`, through the shipped revoke: nothing
    /// is pinned yet, a pairing is still waiting, and the revoke must beat its
    /// late commit. Protects RR-262-4 (stale regrant).
    #[tokio::test]
    async fn revoke_of_an_unpinned_alias_fences_a_pending_pairing() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let srv_peer = PeerId::from_public_key(&key_bytes(3).0).unwrap();
            for target in ["srv", srv_peer.as_str()] {
                let workspace = tempfile::tempdir().expect("workspace");
                let config_path = workspace_p2p_config_path(workspace.path());
                let journal = PairJournal::for_workspace(workspace.path());
                journal
                    .begin_pending(ceremony(1), "srv", key_bytes(3))
                    .unwrap();

                let outcome = revoke_peer(workspace.path(), &config_path, target).await;
                assert!(!outcome.failed, "{}", outcome.text);

                // A restart, then the old decision arrives.
                let late = PairJournal::for_workspace(workspace.path()).commit(&ceremony(1));
                assert!(
                    late.is_err(),
                    "{target}: the late finalizer must be refused"
                );
                assert!(
                    matches!(
                        load_workspace_p2p_config(&config_path),
                        crate::domain::models::P2pConfigState::Absent
                    ),
                    "no pin and no roster was created"
                );
                // The revoke is complete: nothing remains owed.
                let state = std::fs::read_to_string(
                    crate::infrastructure::paths::workspace_p2p_pairing_path(workspace.path()),
                )
                .unwrap();
                assert!(state.contains(r#""revoking": []"#), "{state}");
            }
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// A revoke of a real pin removes it and settles the fence; an unrelated pin
    /// and an unrelated pending pairing are untouched.
    #[tokio::test]
    async fn revoke_of_a_pinned_peer_removes_it_and_spares_everything_else() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let workspace = tempfile::tempdir().expect("workspace");
            let config_path = workspace_p2p_config_path(workspace.path());
            pin_peer_in_workspace_config(&config_path, "srv", &test_key(3)).unwrap();
            pin_peer_in_workspace_config(&config_path, "keep", &test_key(4)).unwrap();
            let journal = PairJournal::for_workspace(workspace.path());
            journal
                .begin_pending(ceremony(1), "srv", key_bytes(3))
                .unwrap();
            journal
                .begin_pending(ceremony(2), "other", key_bytes(5))
                .unwrap();

            let outcome = revoke_peer(workspace.path(), &config_path, "srv").await;
            assert!(!outcome.failed, "{}", outcome.text);
            let crate::domain::models::P2pConfigState::Present(peers) =
                load_workspace_p2p_config(&config_path)
            else {
                panic!("the roster must still load");
            };
            assert_eq!(
                peers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
                ["keep"]
            );
            assert!(journal.commit(&ceremony(1)).is_err());
            assert_eq!(
                journal.commit(&ceremony(2)).unwrap(),
                crate::domain::services::pairing::GrantState::Committed
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// CE-02 / SEC-B-01: a commit was accepted (`Committing`) and the process died
    /// before the pin. The operator revokes by alias or by key. The revoke must beat
    /// the recovery that would stage the pin, and must report only what is true.
    #[tokio::test]
    async fn revoke_during_a_crashed_commit_leaves_nothing_pinned() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let srv_peer = PeerId::from_public_key(&key_bytes(3).0).unwrap();
            for target in ["srv", srv_peer.as_str()] {
                let workspace = tempfile::tempdir().expect("workspace");
                let config_path = workspace_p2p_config_path(workspace.path());
                let journal = PairJournal::for_workspace(workspace.path());
                journal
                    .begin_pending(ceremony(1), "srv", key_bytes(3))
                    .unwrap();
                journal.stage_commit(&ceremony(1)).unwrap();

                let outcome = revoke_peer(workspace.path(), &config_path, target).await;
                assert!(!outcome.failed, "{}", outcome.text);
                let pinned = |config: crate::domain::models::P2pConfigState| match config {
                    crate::domain::models::P2pConfigState::Present(peers) => peers
                        .iter()
                        .filter(|peer| peer.pinned_identity().is_some())
                        .count(),
                    _ => 0,
                };
                assert_eq!(
                    pinned(load_workspace_p2p_config(&config_path)),
                    0,
                    "{target}: the revoke left the peer pinned"
                );
                // Neither a restart's recovery nor the late decision brings it back.
                let restarted = PairJournal::for_workspace(workspace.path());
                restarted.recover().unwrap();
                assert!(restarted.commit(&ceremony(1)).is_err());
                assert_eq!(pinned(load_workspace_p2p_config(&config_path)), 0);
            }
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// SEC-B-03 round 2: a pairing interrupted after its route was staged and before
    /// its pin existed, revoked by peer ID (no roster alias is known), still loses its
    /// route; the same holds when the pairing journal cannot be read.
    #[cfg(feature = "p2p")]
    #[tokio::test]
    async fn revoke_by_peer_id_retires_a_route_staged_before_its_pin() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            const RELAY: &str = "https://relay.example/";
            let peer = PeerId::from_public_key(&key_bytes(3).0).unwrap();
            for unreadable_journal in [false, true] {
                let workspace = tempfile::tempdir().expect("workspace");
                let config_path = workspace_p2p_config_path(workspace.path());
                let reach_path =
                    crate::infrastructure::paths::workspace_p2p_reach_path(workspace.path());
                let journal = PairJournal::for_workspace(workspace.path());
                journal
                    .begin_pending_routed(ceremony(1), "srv", key_bytes(3), Some(RELAY.into()))
                    .unwrap();
                journal.stage_commit(&ceremony(1)).unwrap();
                // The crash: route staged, pin not yet published.
                let lock =
                    crate::adapters::p2p_config::P2pConfigWriteLock::acquire(&config_path).unwrap();
                crate::adapters::p2p_reach::stage_paired_reach_locked(
                    &reach_path,
                    "srv",
                    &crate::adapters::iroh::relay_only_address(&key_bytes(3).0, RELAY).unwrap(),
                    1,
                    &lock,
                )
                .unwrap();
                drop(lock);
                let saved = |path: &std::path::Path| {
                    crate::adapters::p2p_reach::load_workspace_p2p_reach(path)
                        .store()
                        .is_some_and(|store| store.peer("srv").is_some())
                };
                assert!(saved(&reach_path), "premise: the route is on file");
                if unreadable_journal {
                    std::fs::write(
                        crate::infrastructure::paths::workspace_p2p_pairing_path(workspace.path()),
                        "{ not json",
                    )
                    .unwrap();
                }
                let outcome = revoke_peer(workspace.path(), &config_path, peer.as_str()).await;
                assert!(!outcome.failed, "{}", outcome.text);
                assert!(
                    !saved(&reach_path),
                    "unreadable_journal={unreadable_journal}: the route survived"
                );
            }
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// SEC-B-05 round 2: routing mode and target come from one resolution, and an
    /// address refresh for a paired peer leaves its route paired.
    #[cfg(feature = "p2p")]
    #[tokio::test]
    async fn the_routing_mode_is_part_of_the_one_resolution_and_survives_a_refresh() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            const RELAY: &str = "https://relay.example/";
            let workspace = tempfile::tempdir().expect("workspace");
            let config_path = workspace_p2p_config_path(workspace.path());
            let reach_path =
                crate::infrastructure::paths::workspace_p2p_reach_path(workspace.path());
            let journal = PairJournal::for_workspace(workspace.path());
            journal
                .begin_pending_routed(ceremony(1), "srv", key_bytes(3), Some(RELAY.into()))
                .unwrap();
            journal.commit(&ceremony(1)).unwrap();
            pin_peer_in_workspace_config(&config_path, "plain", &test_key(5)).unwrap();
            let (_, address, _, paired) =
                resolve_ping_route(workspace.path(), &config_path, "srv").expect("resolves");
            assert!(paired, "a paired route resolves as paired");

            // A refresh naming the same key must not turn it into an ordinary route.
            let other = crate::adapters::iroh::relay_only_address(
                &key_bytes(3).0,
                "https://elsewhere.example/",
            )
            .unwrap();
            let peer = PeerId::from_public_key(&key_bytes(3).0).unwrap();
            crate::adapters::p2p_reach::record_peer_reach(
                &reach_path,
                &config_path,
                "srv",
                &peer,
                &other,
                2,
            )
            .unwrap();
            let (_, after, _, still_paired) =
                resolve_ping_route(workspace.path(), &config_path, "srv").expect("resolves");
            assert!(still_paired, "the refresh made the route ordinary");
            assert_eq!(
                after, address,
                "a ticket's address replaced the agreed route"
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// SEC-B-11: a frame whose request is cancelled before its record is written is
    /// still recorded; a recorded one is not recorded twice.
    #[cfg(feature = "p2p")]
    #[test]
    fn a_cancelled_attempt_is_recorded_and_a_recorded_one_is_not_repeated() {
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let guard = |ran: &std::sync::Arc<std::sync::atomic::AtomicUsize>| {
            let ran = ran.clone();
            SentButUnrecorded::new(move || {
                ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        };
        drop(guard(&ran));
        assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);
        let mut recorded = guard(&ran);
        recorded.disarm();
        drop(recorded);
        assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// SEC-B-03 / CE-05: a revoke retires the route the pairing saved and ends the
    /// pairing, so putting the same alias and key back by hand does not revive it.
    #[cfg(feature = "p2p")]
    #[tokio::test]
    async fn revoke_retires_the_saved_route_and_the_pairing() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let workspace = tempfile::tempdir().expect("workspace");
            let config_path = workspace_p2p_config_path(workspace.path());
            let reach_path =
                crate::infrastructure::paths::workspace_p2p_reach_path(workspace.path());
            let journal = PairJournal::for_workspace(workspace.path());
            journal
                .begin_pending_routed(
                    ceremony(1),
                    "srv",
                    key_bytes(3),
                    Some("https://relay.example/".to_owned()),
                )
                .unwrap();
            journal.commit(&ceremony(1)).unwrap();
            let owner = |alias| {
                crate::adapters::p2p_reach::owner_routing(&reach_path, alias, journal.exists())
            };
            assert_eq!(
                owner("srv"),
                crate::adapters::p2p_reach::OwnerRouting::Owner
            );

            let outcome = revoke_peer(workspace.path(), &config_path, "srv").await;
            assert!(!outcome.failed, "{}", outcome.text);
            assert!(
                !journal.is_paired("srv"),
                "the pairing ended with the revoke"
            );
            assert_eq!(
                owner("srv"),
                crate::adapters::p2p_reach::OwnerRouting::Ordinary,
                "no route authority remains"
            );

            // The same alias and key, put back by hand: no old relay exception.
            pin_peer_in_workspace_config(&config_path, "srv", &test_key(3)).unwrap();
            let map = crate::adapters::p2p_reach::peer_dial_map_from_workspace(
                workspace.path(),
                &crate::domain::models::RelaySet::empty(),
            );
            let id = test_key(3).peer_id().unwrap();
            assert!(
                map.get(&id).is_none(),
                "a revoked pairing's route was revived"
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// Off check: without pairing state the revoke is byte-for-byte what it was
    /// and creates nothing.
    #[tokio::test]
    async fn revoke_in_a_workspace_that_never_paired_touches_no_pairing_state() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let workspace = tempfile::tempdir().expect("workspace");
            let config_path = workspace_p2p_config_path(workspace.path());
            pin_peer_in_workspace_config(&config_path, "srv", &test_key(3)).unwrap();
            let outcome = revoke_peer(workspace.path(), &config_path, "srv").await;
            let peer = test_key(3).peer_id().unwrap();
            assert_eq!(outcome.text, rows::revocation_text("srv", Some(&peer)));
            assert!(!outcome.failed);
            assert!(
                !crate::infrastructure::paths::workspace_p2p_pairing_path(workspace.path())
                    .exists()
            );
            let missing = revoke_peer(workspace.path(), &config_path, "ghost").await;
            assert_eq!(missing.text, revoke::nothing_recorded_text("ghost"));
            assert!(
                !crate::infrastructure::paths::workspace_p2p_pairing_path(workspace.path())
                    .exists()
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    use crate::adapters::tui::app::InputAction;

    /// Submit `text` through the production composer path, then run the command
    /// arm exactly as `event_loop.rs` dispatches it.
    async fn submit(state: &mut TuiState, app_state: &AppState, text: &str) -> InputAction {
        use crate::domain::events::{DomainInputEvent, DomainKey};
        state.input_buffer = text.to_owned();
        state.cursor_position = text.chars().count();
        let action = crate::adapters::tui::app::handle_input(
            state,
            &DomainInputEvent::SpecialKey(DomainKey::Enter),
        );
        if let InputAction::ExecuteCommand { name, args } = &action {
            match name.as_str() {
                "room" => {
                    crate::infrastructure::runtime::room_bridge::room_command(
                        state,
                        "c1",
                        args.as_deref(),
                        app_state,
                    )
                    .await;
                }
                "peer" => peer_command(state, "c1", args.as_deref(), app_state).await,
                other => panic!("unexpected command {other}"),
            }
        }
        action
    }

    fn painted_rows(state: &TuiState) -> Vec<String> {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        let theme = crate::adapters::tui::theme::Theme::dark();
        terminal
            .draw(|frame| {
                crate::adapters::tui::widgets::chat_pane::render(
                    frame,
                    frame.area(),
                    &crate::domain::models::Conversation::default(),
                    &crate::domain::models::StreamingState::default(),
                    0,
                    true,
                    &theme,
                    &mut crate::adapters::tui::state::TabRenderState::default(),
                    &state.feedback_blocks,
                );
            })
            .expect("draw");
        let buffer = terminal.backend().buffer().clone();
        (0..24)
            .map(|y| {
                (0..80)
                    .map(|x| buffer.cell((x, y)).expect("cell").symbol().to_owned())
                    .collect::<String>()
            })
            .collect()
    }

    fn painted(state: &TuiState, needle: &str) -> bool {
        painted_rows(state).iter().any(|row| row.contains(needle))
    }

    #[tokio::test]
    async fn story21_17_peer_views_replace_and_the_alarm_keeps_its_own_slot() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let workspace = tempfile::tempdir().expect("workspace");
            let (app_state, _rx) =
                super::super::transparency_bridge::bridge_app_state(workspace.path());
            let config_path = workspace_p2p_config_path(workspace.path());
            std::fs::create_dir_all(config_path.parent().expect("config dir")).expect("config dir");
            std::fs::write(&config_path, "{").expect("malformed config");
            let mut state = TuiState::new(80, 24);

            peer_command(&mut state, "c1", Some("list"), &app_state).await;
            peer_command(&mut state, "c1", Some("list"), &app_state).await;
            let stacked = painted_rows(&state)
                .iter()
                .filter(|row| row.contains("Transport peers"))
                .count();
            assert_eq!(
                stacked, 1,
                "the second list replaces the first, no stacking"
            );
            let second_list = state.feedback_blocks.get("peer").map(|b| b.message.clone());
            peer_command(&mut state, "c1", Some("revoke nobody"), &app_state).await;

            let keys: Vec<&str> = state.feedback_blocks.keys().map(String::as_str).collect();
            assert_eq!(
                keys,
                ["peer", "peer-alarm"],
                "stable ids, alarm in its own slot"
            );
            assert_eq!(
                state.feedback_blocks.get("peer").map(|b| b.message.clone()),
                second_list
            );
            let order: Vec<&str> =
                crate::adapters::tui::views::in_render_order(&state.feedback_blocks)
                    .map(|b| b.id.as_str())
                    .collect();
            assert_eq!(order.last(), Some(&"peer-alarm"));
        })
        .await
        .expect("the test must finish in bounded time");
    }

    #[tokio::test]
    async fn story21_17_room_and_peer_views_leave_at_the_next_submission() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let workspace = tempfile::tempdir().expect("workspace");
            let (app_state, _rx) =
                super::super::transparency_bridge::bridge_app_state(workspace.path());
            let mut state = TuiState::new(80, 24);
            state.focus = crate::domain::models::FocusState::Input;
            crate::adapters::tui::views::show_view(
                &mut state.feedback_blocks,
                crate::adapters::tui::views::ViewKind::TeamStatus,
                "team-status",
                crate::domain::models::FeedbackLevel::Info,
                "team status survives",
            );

            submit(&mut state, &app_state, "/room role list").await;
            assert!(
                state.input_buffer.is_empty(),
                "the composer clears on submit"
            );
            assert!(state.feedback_blocks.contains_key("room-role"));
            assert!(painted(&state, "room roles"), "{:#?}", painted_rows(&state));

            submit(&mut state, &app_state, "/peer list").await;
            assert!(
                state.input_buffer.is_empty(),
                "the composer clears on submit"
            );
            assert!(state.feedback_blocks.contains_key("peer"));
            assert!(painted(&state, "Transport peers"));
            assert!(!state.feedback_blocks.contains_key("room-role"));
            assert!(!painted(&state, "room roles"));

            // A slash command that paints no view (`/ml`), typed key by key with the
            // autocomplete popup open, retires the peer view as the first effect of
            // the submission. The popup may need a second Enter (accept, then run).
            submit(&mut state, &app_state, "/peer list").await;
            assert!(painted(&state, "Transport peers"));
            for ch in "/ml".chars() {
                let event = crate::domain::events::DomainInputEvent::KeyPress(ch);
                crate::adapters::tui::app::handle_input(&mut state, &event);
            }
            assert!(state.autocomplete.is_open(), "the slash popup is open");
            let enter = crate::domain::events::DomainInputEvent::SpecialKey(
                crate::domain::events::DomainKey::Enter,
            );
            let mut enters = 0;
            let action = loop {
                enters += 1;
                let action = crate::adapters::tui::app::handle_input(&mut state, &enter);
                if matches!(action, InputAction::ExecuteCommand { .. }) || enters == 2 {
                    break action;
                }
            };
            assert!(
                matches!(&action, InputAction::ExecuteCommand { name, .. } if name == "ml"),
                "Enter x{enters} must execute /ml, got {action:?}"
            );
            assert!(
                state.input_buffer.is_empty(),
                "the composer clears on submit"
            );
            assert!(!state.feedback_blocks.contains_key("peer"));
            assert!(!painted(&state, "Transport peers"));
            submit(&mut state, &app_state, "/peer list").await;

            let action = submit(&mut state, &app_state, "hello").await;
            assert!(matches!(&action, InputAction::SubmitMessage(text) if text == "hello"));
            let keys: Vec<&str> = state.feedback_blocks.keys().map(String::as_str).collect();
            assert_eq!(keys, ["team-status"]);
            assert!(painted(&state, "team status survives"));
            assert!(!painted(&state, "Transport peers"));
            assert!(!painted(&state, "room roles"));
        })
        .await
        .expect("the test must finish in bounded time");
    }
}

/// Story 26.2 slice 4: the transport owner serves probe and route requests from the
/// files on disk, through the one running transport, and a revoke on the far side
/// is felt on the very next probe over the same warm connection.
#[cfg(all(test, unix, feature = "p2p"))]
mod owner_tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::*;
    use crate::adapters::daemon::server::PeerOwnerPort as _;
    use crate::adapters::iroh::{IrohPeerTransport, WorkspaceProbeGate};
    use crate::adapters::p2p_config::pin_peer_in_workspace_config;
    use crate::adapters::p2p_reach::record_peer_reach;
    use crate::domain::models::{PeerTicket, RelayMode};
    use crate::domain::ports::PeerTransport as _;

    fn signing(seed: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
    }

    fn pin(seed: u8) -> PinnedKey {
        PeerTicket::mint(&signing(seed), Vec::new(), i64::MAX, None)
            .expect("ticket")
            .offered_key
    }

    struct Host {
        dir: tempfile::TempDir,
        transport: Arc<IrohPeerTransport>,
    }

    async fn host(seed: u8) -> Host {
        Host {
            dir: tempfile::tempdir().expect("dir"),
            transport: Arc::new(
                IrohPeerTransport::bind([seed; 32], HashMap::new(), &RelayMode::Disabled)
                    .await
                    .expect("bind"),
            ),
        }
    }

    impl Host {
        fn config(&self) -> std::path::PathBuf {
            workspace_p2p_config_path(self.dir.path())
        }

        fn owner(&self, seed: u8) -> TransportOwner {
            TransportOwner::new(
                self.transport.clone(),
                self.dir.path().to_path_buf(),
                crate::adapters::rap::AgentSigner::from_signing_key(signing(seed)),
            )
        }
    }

    fn rendered(outcome: PeerOwnerOutcome) -> (String, bool) {
        match outcome {
            PeerOwnerOutcome::Rendered { text, failed } => (text, failed),
            other => panic!("expected rendered text, got {other:?}"),
        }
    }

    /// SEC-B-09: stage/remove reconcile durable state. An alias with no confirmed
    /// pairing route is not staged, and a route is withdrawn only once its peer is
    /// no longer pinned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn route_steps_reconcile_durable_grants_and_do_not_obey_imperatives() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let (a, b) = (host(1).await, host(2).await);
            pin_peer_in_workspace_config(&a.config(), "b", &pin(2)).expect("a pins b");
            let b_id = pin(2).peer_id().expect("peer id");
            record_peer_reach(
                &crate::infrastructure::paths::workspace_p2p_reach_path(a.dir.path()),
                &a.config(),
                "b",
                &b_id,
                &b.transport.local_address().expect("address"),
                1,
            )
            .expect("reach");
            let owner = a.owner(1);
            // Pinned, reachable, but never paired: staging is refused.
            let (text, _) = match owner
                .handle(PeerOwnerRequest::StageRoute { alias: "b".into() })
                .await
            {
                PeerOwnerOutcome::Refused { reason } => (reason, true),
                other => panic!("expected a refusal, got {other:?}"),
            };
            assert!(text.contains("no confirmed pairing route"), "{text}");
            assert!(!a.transport.has_route(&b_id));
            // A live, still-pinned peer's route is not withdrawn on request.
            a.transport
                .stage_route(&b_id, &b.transport.local_address().expect("address"))
                .await
                .expect("stage");
            match owner
                .handle(PeerOwnerRequest::RemoveRoute {
                    peer: b_id.as_str().to_owned(),
                })
                .await
            {
                PeerOwnerOutcome::Refused { reason } => {
                    assert!(reason.contains("still pinned"), "{reason}");
                }
                other => panic!("expected a refusal, got {other:?}"),
            }
            assert!(a.transport.has_route(&b_id));
            // Once the pin is gone, the removal reconciles it.
            crate::adapters::p2p_config::remove_peer_from_workspace_config(&a.config(), "b")
                .expect("revoke");
            assert!(matches!(
                owner
                    .handle(PeerOwnerRequest::RemoveRoute {
                        peer: b_id.as_str().to_owned(),
                    })
                    .await,
                PeerOwnerOutcome::Done
            ));
            assert!(!a.transport.has_route(&b_id));
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// SEC-B-11: a revoke's route removal has capacity of its own, however many
    /// probes and pings occupy the others.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn route_removal_has_reserved_capacity_when_every_other_slot_is_busy() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let a = host(1).await;
            let owner = a.owner(1);
            let _busy = owner
                .slots
                .try_acquire_many(u32::try_from(OWNER_MAX_CONCURRENT).unwrap())
                .expect("fill every probe and ping slot");
            let busy = owner
                .handle(PeerOwnerRequest::Probe { alias: "b".into() })
                .await;
            assert!(
                matches!(&busy, PeerOwnerOutcome::Refused { reason } if reason.contains("busy")),
                "{busy:?}"
            );
            let gone = pin(2).peer_id().expect("peer id");
            assert!(matches!(
                owner
                    .handle(PeerOwnerRequest::RemoveRoute {
                        peer: gone.as_str().to_owned(),
                    })
                    .await,
                PeerOwnerOutcome::Done
            ));
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// SEC-B-11: a batch is re-judged before each later frame.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_batch_stops_when_the_peer_is_unpinned_or_the_route_is_replaced() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let (a, b) = (host(1).await, host(2).await);
            pin_peer_in_workspace_config(&a.config(), "b", &pin(2)).expect("a pins b");
            let b_id = pin(2).peer_id().expect("peer id");
            let address = b.transport.local_address().expect("address");
            a.transport
                .stage_route(&b_id, &address)
                .await
                .expect("stage");
            let start = a.transport.route_generation(&b_id);
            assert!(batch_still_trusted(&a.transport, a.dir.path(), &b_id, start).await);
            // A replaced route ends the batch it started under.
            a.transport
                .stage_route(&b_id, &address)
                .await
                .expect("restage");
            assert!(!batch_still_trusted(&a.transport, a.dir.path(), &b_id, start).await);
            let start = a.transport.route_generation(&b_id);
            // So does the revoke.
            crate::adapters::p2p_config::remove_peer_from_workspace_config(&a.config(), "b")
                .expect("revoke");
            assert!(!batch_still_trusted(&a.transport, a.dir.path(), &b_id, start).await);
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// SEC-B-09 / CE-05 round 2: a stage that resolved a pin before a revoke cannot
    /// resume afterwards and install its old resolution.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stage_waits_for_reconciliation_and_is_refused_after_the_revoke() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let (a, b) = (host(1).await, host(2).await);
            pin_peer_in_workspace_config(&a.config(), "b", &pin(2)).expect("a pins b");
            let b_id = pin(2).peer_id().expect("peer id");
            let lock =
                crate::adapters::p2p_config::P2pConfigWriteLock::acquire(&a.config()).unwrap();
            crate::adapters::p2p_reach::stage_paired_reach_locked(
                &crate::infrastructure::paths::workspace_p2p_reach_path(a.dir.path()),
                "b",
                &b.transport.local_address().expect("address"),
                1,
                &lock,
            )
            .expect("paired route");
            drop(lock);
            let owner = Arc::new(a.owner(1));
            // A reconciliation is in flight (the guard stands for one).
            let in_flight = owner.reconcile.lock().await;
            let mut staging = {
                let owner = Arc::clone(&owner);
                tokio::spawn(async move {
                    owner
                        .handle(PeerOwnerRequest::StageRoute { alias: "b".into() })
                        .await
                })
            };
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(300), &mut staging)
                    .await
                    .is_err(),
                "the stage did not wait for the reconciliation in flight"
            );
            // The revoke lands while it waits.
            crate::adapters::p2p_config::remove_peer_from_workspace_config(&a.config(), "b")
                .expect("revoke");
            drop(in_flight);
            let outcome = staging.await.expect("join");
            assert!(
                matches!(outcome, PeerOwnerOutcome::Refused { .. }),
                "{outcome:?}"
            );
            assert!(
                !a.transport.has_route(&b_id),
                "a stale stage installed a route"
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// CE-06: for a paired peer, reach is claimed only over the relay the pairing
    /// agreed. A direct path is reported as exactly that, not as reached.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_paired_probe_that_did_not_take_the_agreed_relay_is_not_reported_reached() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let (a, b) = (host(1).await, host(2).await);
            pin_peer_in_workspace_config(&b.config(), "a", &pin(1)).expect("b pins a");
            b.transport.set_probe_gate(Arc::new(WorkspaceProbeGate::new(
                b.dir.path().to_path_buf(),
            )));
            pin_peer_in_workspace_config(&a.config(), "b", &pin(2)).expect("a pins b");
            let b_id = pin(2).peer_id().expect("peer id");
            // A paired route (as a pairing stages it), but over a direct address.
            let lock =
                crate::adapters::p2p_config::P2pConfigWriteLock::acquire(&a.config()).unwrap();
            crate::adapters::p2p_reach::stage_paired_reach_locked(
                &crate::infrastructure::paths::workspace_p2p_reach_path(a.dir.path()),
                "b",
                &b.transport.local_address().expect("address"),
                1,
                &lock,
            )
            .expect("paired route");
            drop(lock);
            let (text, failed) = rendered(
                a.owner(1)
                    .handle(PeerOwnerRequest::Probe { alias: "b".into() })
                    .await,
            );
            assert!(failed, "{text}");
            assert!(!text.contains("is reachable:"), "{text}");
            assert!(text.contains("not through the relay agreed"), "{text}");
            let _ = b_id;
        })
        .await
        .expect("the test must finish in bounded time");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_probe_reaches_a_paired_peer_and_a_revoke_there_is_felt_on_the_warm_connection() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let (a, b) = (host(1).await, host(2).await);
            // B pins A and answers probes; A pins B and has B's address on file.
            pin_peer_in_workspace_config(&b.config(), "a", &pin(1)).expect("b pins a");
            b.transport.set_probe_gate(Arc::new(WorkspaceProbeGate::new(
                b.dir.path().to_path_buf(),
            )));
            pin_peer_in_workspace_config(&a.config(), "b", &pin(2)).expect("a pins b");
            let b_id = pin(2).peer_id().expect("peer id");
            record_peer_reach(
                &workspace_p2p_reach_path(a.dir.path()),
                &a.config(),
                "b",
                &b_id,
                &b.transport.local_address().expect("address"),
                1,
            )
            .expect("reach");
            let owner = a.owner(1);

            let (text, failed) = rendered(
                owner
                    .handle(PeerOwnerRequest::Probe {
                        alias: "b".to_owned(),
                    })
                    .await,
            );
            assert!(!failed, "{text}");
            assert!(
                text.contains("b is reachable") && text.contains("No message was sent."),
                "{text}"
            );
            assert!(
                a.transport.has_route(&b_id),
                "the route was staged on demand"
            );

            // B revokes A. The very next probe, on the connection that is already open,
            // is refused by B's per-frame pin check.
            remove_peer_from_workspace_config(&b.config(), "a").expect("revoke");
            let (text, failed) = rendered(
                owner
                    .handle(PeerOwnerRequest::Probe {
                        alias: "b".to_owned(),
                    })
                    .await,
            );
            assert!(failed);
            assert_eq!(text, "b did not admit this frame. Nothing was delivered.");
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// No owner, no probe: the CLI never falls back to an endpoint of its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_a_running_owner_a_probe_sends_nothing_and_says_so() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let a = host(1).await;
            pin_peer_in_workspace_config(&a.config(), "b", &pin(2)).expect("pin");
            let b_id = pin(2).peer_id().expect("peer id");
            record_peer_reach(
                &workspace_p2p_reach_path(a.dir.path()),
                &a.config(),
                "b",
                &b_id,
                &a.transport.local_address().expect("address"),
                1,
            )
            .expect("reach");
            let mut out = Vec::new();
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                run_cli_via_owner(
                    a.dir.path(),
                    &a.config(),
                    "b",
                    PeerOwnerRequest::Probe {
                        alias: "b".to_owned(),
                    },
                    &mut out,
                ),
            )
            .await
            .expect("bounded");
            assert!(outcome.is_err());
            let text = String::from_utf8(out).expect("utf8");
            assert!(
                text.contains("No running rustain daemon") && text.contains("nothing was sent"),
                "{text}"
            );
            assert!(!a.transport.has_route(&b_id), "nothing staged by asking");
        })
        .await
        .expect("the test must finish in bounded time");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn requests_for_an_unknown_peer_are_refused_before_anything_is_sent_and_removal_is_idempotent()
     {
        let a = host(1).await;
        let owner = a.owner(1);
        let PeerOwnerOutcome::Refused { reason } = owner
            .handle(PeerOwnerRequest::Probe {
                alias: "nobody".to_owned(),
            })
            .await
        else {
            panic!("an unknown alias must be refused");
        };
        assert!(
            reason.starts_with("Cannot probe nobody") && reason.contains("Nothing was sent."),
            "{reason}"
        );
        let PeerOwnerOutcome::Refused { reason } = owner
            .handle(PeerOwnerRequest::Ping {
                alias: "nobody".to_owned(),
                count: 1,
                interval_ms: 0,
            })
            .await
        else {
            panic!("an unknown alias must be refused");
        };
        assert!(reason.starts_with("Cannot ping nobody"), "{reason}");
        // The owner bounds what an IPC client can ask for.
        for (count, interval_ms) in [
            (0, 0),
            (OWNER_MAX_PING_COUNT + 1, 0),
            (1, OWNER_MAX_INTERVAL_MS + 1),
        ] {
            assert!(matches!(
                owner
                    .handle(PeerOwnerRequest::Ping {
                        alias: "nobody".to_owned(),
                        count,
                        interval_ms,
                    })
                    .await,
                PeerOwnerOutcome::Refused { .. }
            ));
        }
        let peer = pin(2).peer_id().expect("peer id");
        for _ in 0..2 {
            assert_eq!(
                owner
                    .handle(PeerOwnerRequest::RemoveRoute {
                        peer: peer.as_str().to_owned(),
                    })
                    .await,
                PeerOwnerOutcome::Done
            );
        }
        assert!(matches!(
            owner
                .handle(PeerOwnerRequest::RemoveRoute {
                    peer: "not a peer".to_owned(),
                })
                .await,
            PeerOwnerOutcome::Refused { .. }
        ));
    }

    /// Story 26.3: no composition binds a conversation sender, so a daemon's owner
    /// refuses every conversation request, even for a pinned and paired-looking
    /// alias, and stages nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_owner_with_no_conversation_composed_refuses_converse_and_observe_and_sends_nothing()
    {
        let (a, b) = (host(1).await, host(2).await);
        pin_peer_in_workspace_config(&a.config(), "b", &pin(2)).expect("pin");
        let b_id = pin(2).peer_id().expect("peer id");
        record_peer_reach(
            &workspace_p2p_reach_path(a.dir.path()),
            &a.config(),
            "b",
            &b_id,
            &b.transport.local_address().expect("address"),
            1,
        )
        .expect("reach");
        let owner = a.owner(1);
        for outcome in [
            owner
                .handle(PeerOwnerRequest::Converse {
                    alias: "b".to_owned(),
                    mode: crate::domain::models::conversation_delivery::DeliveryMode::Steer,
                    intent: crate::adapters::daemon::protocol::ConverseIntent::Text,
                    thread: None,
                    body: crate::adapters::daemon::protocol::RedactedText::new("hello".to_owned()),
                })
                .await,
            owner
                .handle(PeerOwnerRequest::Observe {
                    attempt: "a-1".to_owned(),
                    after: 0,
                    wait_ms: 0,
                })
                .await,
        ] {
            let PeerOwnerOutcome::Refused { reason } = outcome else {
                panic!("a conversation request must be refused: {outcome:?}");
            };
            assert!(reason.contains("not enabled on this daemon"), "{reason}");
        }
        assert!(!a.transport.has_route(&b_id), "refusing stages no route");
    }

    /// Story 26.3: with a sender bound (tests only until slice 6) the owner hands the text to
    /// the link and answers ids only, streams the attempt's receipts to `Observe`, finds a
    /// reply's ask in the host's own mailbox rather than from the operator's words, and passes
    /// the 26.2 revoke event on to the host.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_bound_owner_hands_text_to_the_link_answers_ids_only_and_streams_receipts() {
        use crate::adapters::conversation_attempt_store::FileAttemptStore;
        use crate::adapters::p2p_config::remove_peer_from_workspace_config;
        use crate::adapters::rap::{
            Answer, ArrivalVerdict, ContentArrival, ConversationHost, ConversationLink, PairedPeer,
            WIRE_VERSION,
        };
        use crate::domain::models::conversation_delivery::{
            AskAddressee, AskHandle, Cursor, DeliveryReceipt, LocalPrincipal, MessageId, Principal,
            ReadHandle, RefusalReason, SessionIncarnation, ThreadId, WatchRefusal, WatchResult,
        };
        use crate::domain::models::{AgentEnvelope, FrameVerdict, PathObservation};

        struct Host {
            peer: PeerId,
            asks: Vec<(AskHandle, AskAddressee)>,
            revoked: parking_lot::Mutex<Vec<PeerId>>,
        }
        #[async_trait::async_trait]
        impl ConversationHost for Host {
            fn local(&self) -> LocalPrincipal {
                LocalPrincipal::parse("a").unwrap()
            }
            fn incarnation(&self) -> SessionIncarnation {
                SessionIncarnation::from_bytes([1; 16])
            }
            async fn paired(&self, peer: &PeerId) -> Option<PairedPeer> {
                (*peer == self.peer).then(|| PairedPeer {
                    alias: "b".into(),
                    generation: 1,
                })
            }
            fn receives_from(&self, _: &PeerId) -> bool {
                true
            }
            fn sends_to(&self, _: &PeerId) -> bool {
                true
            }
            fn agent_may_send(&self, _: &PeerId) -> bool {
                false
            }
            async fn arrival(&self, _: ContentArrival) -> ArrivalVerdict {
                ArrivalVerdict::Unavailable
            }
            fn register_ask(&self, _: AskHandle, _: u64) -> Result<(), RefusalReason> {
                Ok(())
            }
            fn reply_accepted(&self, _: &AskHandle) {}
            fn peer_revoked(&self, peer: &PeerId) {
                self.revoked.lock().push(peer.clone());
            }
            fn reply_wanted(&self) -> Vec<(AskHandle, AskAddressee)> {
                self.asks.clone()
            }
            fn watch(&self, _: &ReadHandle, _: Option<&Cursor>) -> WatchResult {
                WatchResult::Refused(WatchRefusal::StaleHandle)
            }
        }

        struct Scripted(parking_lot::Mutex<Vec<serde_json::Value>>);
        #[async_trait::async_trait]
        impl crate::domain::ports::PeerTransport for Scripted {
            fn local_address(
                &self,
            ) -> Result<PeerAddress, crate::domain::ports::PeerTransportError> {
                PeerAddress::from_bytes(vec![1])
            }
            async fn dial(
                &self,
                _: &PeerId,
            ) -> Result<(), crate::domain::ports::PeerTransportError> {
                Ok(())
            }
            async fn send_to(
                &self,
                _: &PeerId,
                envelope: AgentEnvelope<serde_json::Value>,
            ) -> Result<FrameVerdict, crate::domain::ports::PeerTransportError> {
                self.0.lock().push(envelope.body.clone());
                let answer = if envelope.body["op"] == "hello" {
                    Answer::Offer {
                        v: WIRE_VERSION,
                        to: envelope.signer.peer_id.as_str().to_owned(),
                        incarnation: SessionIncarnation::from_bytes([5; 16]),
                    }
                } else {
                    Answer::Verdict {
                        v: WIRE_VERSION,
                        receipt: DeliveryReceipt::Queued,
                    }
                };
                Ok(FrameVerdict::accepted(PathObservation::Direct)
                    .with_answer(serde_json::to_string(&answer).unwrap()))
            }
            fn inbound(
                &self,
            ) -> Result<
                tokio::sync::mpsc::Receiver<crate::domain::ports::InboundFrame>,
                crate::domain::ports::PeerTransportError,
            > {
                Err(crate::domain::ports::PeerTransportError::InboundUnavailable)
            }
            async fn shutdown(&self) -> Result<(), crate::domain::ports::PeerTransportError> {
                Ok(())
            }
        }

        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let (a, b) = (host(1).await, host(2).await);
            pin_peer_in_workspace_config(&a.config(), "b", &pin(2)).expect("pin");
            let b_id = pin(2).peer_id().expect("peer id");
            record_peer_reach(
                &workspace_p2p_reach_path(a.dir.path()),
                &a.config(),
                "b",
                &b_id,
                &b.transport.local_address().expect("address"),
                1,
            )
            .expect("reach");
            let open_ask = AskHandle {
                asker: Principal::Paired {
                    peer: b_id.clone(),
                    pair_generation: 1,
                },
                asker_incarnation: SessionIncarnation::from_bytes([7; 16]),
                addressee: Principal::Local(LocalPrincipal::parse("a").unwrap()),
                addressee_incarnation: SessionIncarnation::from_bytes([1; 16]),
                thread: ThreadId::parse("t-ask").unwrap(),
                message: MessageId::parse("m-ask").unwrap(),
            };
            let conversation_host = Arc::new(Host {
                peer: b_id.clone(),
                asks: vec![(open_ask, AskAddressee::Agent)],
                revoked: parking_lot::Mutex::new(Vec::new()),
            });
            let wire = Arc::new(Scripted(parking_lot::Mutex::new(Vec::new())));
            let store_dir = tempfile::tempdir().expect("store dir");
            let link = ConversationLink::new(
                wire.clone(),
                crate::adapters::rap::AgentSigner::from_signing_key(signing(1)),
                conversation_host.clone(),
                Arc::new(FileAttemptStore::open(store_dir.path()).expect("store")),
                || chrono::Utc::now().timestamp_millis(),
            );
            let owner = a.owner(1).with_conversation(link);
            let converse = |intent, text: &str| PeerOwnerRequest::Converse {
                alias: "b".to_owned(),
                mode: crate::domain::models::conversation_delivery::DeliveryMode::Steer,
                intent,
                thread: None,
                body: crate::adapters::daemon::protocol::RedactedText::new(text.to_owned()),
            };
            use crate::adapters::daemon::protocol::ConverseIntent;

            let PeerOwnerOutcome::Submitted {
                attempt,
                thread,
                message,
            } = owner
                .handle(converse(
                    ConverseIntent::Ask(AskAddressee::Agent),
                    "the private question",
                ))
                .await
            else {
                panic!("a bound owner submits");
            };
            assert!(
                !format!("{thread}{message}{attempt}").contains("private"),
                "ids only"
            );
            let PeerOwnerOutcome::Events { observation } = owner
                .handle(PeerOwnerRequest::Observe {
                    attempt: attempt.clone(),
                    after: 0,
                    wait_ms: 20_000,
                })
                .await
            else {
                panic!("observe answers with events");
            };
            assert_eq!(observation.events.len(), 1);
            assert_eq!(observation.events[0].receipt, DeliveryReceipt::Queued);
            assert_eq!(observation.next, 1);
            // Nothing new: an empty page after the last event, not a repeat.
            let PeerOwnerOutcome::Events { observation } = owner
                .handle(PeerOwnerRequest::Observe {
                    attempt,
                    after: 1,
                    wait_ms: 50,
                })
                .await
            else {
                panic!("events");
            };
            assert!(observation.events.is_empty());
            assert!(matches!(
                owner
                    .handle(PeerOwnerRequest::Observe {
                        attempt: "a-nope".into(),
                        after: 0,
                        wait_ms: 0
                    })
                    .await,
                PeerOwnerOutcome::Refused { .. }
            ));
            let sent = wire.0.lock().clone();
            assert_eq!(
                sent.iter()
                    .map(|b| b["op"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["hello", "content"]
            );
            assert_eq!(sent[1]["body"], "the private question");

            // A reply is found in the host's own mailbox; the operator's words never build a handle.
            assert!(matches!(
                owner
                    .handle(converse(
                        ConverseIntent::Reply {
                            thread: "t-ask".into(),
                            message: "m-ask".into()
                        },
                        "the answer"
                    ))
                    .await,
                PeerOwnerOutcome::Submitted { .. }
            ));
            let PeerOwnerOutcome::Refused { reason } = owner
                .handle(converse(
                    ConverseIntent::Reply {
                        thread: "t-ask".into(),
                        message: "m-other".into(),
                    },
                    "to nothing",
                ))
                .await
            else {
                panic!("a reply to an ask that is not open is refused");
            };
            assert!(
                reason.contains("no open ask") && reason.contains("Nothing was sent"),
                "{reason}"
            );

            // The 26.2 revoke event reaches the host (the pin must already be gone).
            remove_peer_from_workspace_config(&a.config(), "b").expect("revoke");
            assert_eq!(
                owner
                    .handle(PeerOwnerRequest::RemoveRoute {
                        peer: b_id.as_str().to_owned()
                    })
                    .await,
                PeerOwnerOutcome::Done
            );
            assert_eq!(conversation_host.revoked.lock().clone(), [b_id]);
        })
        .await
        .expect("the test must finish in bounded time");
    }
}

/// Story 26.3 slice 3: `peer send` refuses locally what it can, streams only
/// body-free lines, and stops at a terminal state or its deadline.
#[cfg(test)]
mod send_tests {
    use super::*;
    use crate::adapters::rap::{Observation, Observed};
    use crate::domain::models::conversation_delivery::{
        AskAddressee, DeliveryMode, HeldReason, LastConfirmed, MessageId,
    };

    fn events(
        items: Vec<(DeliveryReceipt, bool)>,
        next: usize,
        terminal: bool,
    ) -> PeerOwnerOutcome {
        PeerOwnerOutcome::Events {
            observation: Observation {
                events: items
                    .into_iter()
                    .map(|(receipt, late)| Observed { receipt, late })
                    .collect(),
                next,
                terminal,
            },
        }
    }

    use crate::domain::models::conversation_delivery::DeliveryReceipt;

    #[tokio::test(start_paused = true)]
    async fn the_stream_prints_each_receipt_once_in_order_and_stops_at_the_terminal_state() {
        let mut pages = vec![
            events(vec![(DeliveryReceipt::Queued, false)], 1, false),
            events(
                vec![(DeliveryReceipt::Held(HeldReason::ExplicitHold), false)],
                2,
                false,
            ),
            events(vec![(DeliveryReceipt::Admitted, false)], 3, false),
            events(
                vec![(
                    DeliveryReceipt::Answered(MessageId::parse("m-reply").unwrap()),
                    false,
                )],
                4,
                true,
            ),
        ]
        .into_iter();
        let mut afters = Vec::new();
        let mut call = |request: PeerOwnerRequest| {
            if let PeerOwnerRequest::Observe { after, .. } = &request {
                afters.push(*after);
            }
            let page = pages.next().expect("no more than four requests");
            async move { Ok::<_, OwnerCallError>(page) }
        };
        let mut out = Vec::new();
        let last = follow_attempt(
            &mut call,
            "srv",
            "a-1",
            std::time::Duration::from_secs(60),
            &mut out,
        )
        .await
        .expect("followed");
        assert!(matches!(last, Some(DeliveryReceipt::Answered(_))));
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert!(lines[0].starts_with("queued at srv"));
        assert!(lines[1].starts_with("held at srv"));
        assert!(lines[2].starts_with("admitted") && lines[2].contains("not completion"));
        assert!(lines[3].starts_with("answered by srv"));
        assert_eq!(
            afters,
            [0, 1, 2, 3],
            "each request resumes after what it saw"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_unknown_outcome_ends_the_stream_and_says_not_to_resend_and_late_evidence_is_labelled()
     {
        let mut pages = vec![events(
            vec![(DeliveryReceipt::Unknown(LastConfirmed::Nothing), false)],
            1,
            true,
        )]
        .into_iter();
        let mut call = |_request: PeerOwnerRequest| {
            let page = pages.next().expect("one request");
            async move { Ok::<_, OwnerCallError>(page) }
        };
        let mut out = Vec::new();
        let last = follow_attempt(
            &mut call,
            "srv",
            "a-1",
            std::time::Duration::from_secs(60),
            &mut out,
        )
        .await
        .expect("followed");
        assert!(matches!(last, Some(DeliveryReceipt::Unknown(_))));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Do not resend blindly"), "{text}");
        assert!(
            !text.contains("not sent") && !text.contains("refused"),
            "{text}"
        );
        let late = send::receipt_text("srv", &DeliveryReceipt::Queued, true);
        assert!(late.starts_with("later, queued"), "{late}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_deadline_stops_following_without_calling_it_a_failure() {
        let mut call = |request: PeerOwnerRequest| async move {
            if let PeerOwnerRequest::Observe { wait_ms, .. } = request {
                tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
            }
            Ok::<_, OwnerCallError>(events(Vec::new(), 0, false))
        };
        let mut out = Vec::new();
        let last = follow_attempt(
            &mut call,
            "srv",
            "a-1",
            std::time::Duration::from_secs(25),
            &mut out,
        )
        .await
        .expect("followed");
        assert!(last.is_none());
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("Stopped following after 25 s") && text.contains("not a failure"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn arguments_that_cannot_work_are_refused_before_the_owner_is_asked() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::infrastructure::paths::workspace_p2p_config_path(dir.path());
        let args =
            |body: &str, reply_to: Option<&'static str>, thread: Option<&'static str>| SendArgs {
                alias: "srv",
                mode: DeliveryMode::Steer,
                ask: None::<AskAddressee>,
                reply_to,
                thread,
                wait: std::time::Duration::from_secs(1),
                body: body.to_owned(),
            };
        for (arguments, expected) in [
            (
                args("   \n", None, None),
                "the message on standard input is empty",
            ),
            (
                args("x", Some("no-slash"), None),
                "--reply-to takes THREAD/MESSAGE",
            ),
            (
                args("x", None, Some("bad thread!")),
                "a thread id is 1 to 64",
            ),
            (
                args(&"x".repeat(send::MAX_SEND_BYTES + 1), None, None),
                "longer than",
            ),
        ] {
            let mut out = Vec::new();
            let result = run_cli_send(dir.path(), &config, arguments, &mut out).await;
            assert!(result.is_err());
            let text = String::from_utf8(out).unwrap();
            assert!(
                text.contains(expected) && text.contains("Nothing was sent"),
                "{text}"
            );
        }
        // A valid request to an alias this host does not have never reaches a daemon.
        let mut out = Vec::new();
        assert!(
            run_cli_send(dir.path(), &config, args("hello", None, None), &mut out)
                .await
                .is_err()
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("Cannot send to srv"), "{text}");
    }

    #[test]
    fn a_request_carrying_text_never_prints_its_text() {
        let request = PeerOwnerRequest::Converse {
            alias: "srv".to_owned(),
            mode: DeliveryMode::Steer,
            intent: crate::adapters::daemon::protocol::ConverseIntent::Text,
            thread: None,
            body: crate::adapters::daemon::protocol::RedactedText::new(
                "the secret plan".to_owned(),
            ),
        };
        let shown = format!("{request:?}");
        assert!(!shown.contains("secret plan"), "{shown}");
        assert!(shown.contains("15 bytes"), "{shown}");
        // It still crosses the local socket intact.
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("the secret plan"));
    }
}
