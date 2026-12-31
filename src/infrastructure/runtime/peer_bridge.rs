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
use crate::adapters::peer_authority;
use crate::adapters::peer_authority::RouteClear;
use crate::adapters::peer_authority::{JournalError, Pairings, RevokeOutcome};
use crate::adapters::tui::decision_queue::{self, PendingPeerAdd};
use crate::adapters::tui::state::TuiState;
use crate::domain::models::{
    P2pConfigState, PeerAdmissionOutcome, PeerId, PeerTicket, PinnedKey, RoomEvent,
};
use crate::domain::ports::PeerAddress;
#[cfg(all(unix, feature = "p2p"))]
use crate::domain::services::pairing::AuthorityTuple;
use crate::domain::services::peer_admission::{
    PeerImportVerdict, PeerRevokeVerdict, peer_import_verdict,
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
            let routing = peer_authority::owner_route(&workspace, alias);
            if let peer_authority::OwnerRouting::Unreadable(reason) = &routing {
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
            match resolve_ping_route(&workspace, alias) {
                Err(refusal) => {
                    writeln!(stdout, "{}", rows::ping_refusal_text(alias, &refusal))?;
                    anyhow::bail!("peer ping refused before anything was sent");
                }
                Ok((_, _, _, true)) => {
                    run_cli_via_owner(
                        &workspace,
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
        PeerAction::List { json } => list::render_peer_list(
            &peer_authority::effective_peers(&workspace).into_roster(),
            list::listen_flag(&config_path),
            &relay,
            *json,
            &mut stdout,
        ),
        PeerAction::Show { alias } => {
            let peers = peer_authority::effective_peers(&workspace);
            show::render_peer_show(alias, &peers, &relay, &mut stdout)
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
    let config = peer_authority::roster_at(config_path);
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
    // Question 47, option A: a pairing that names this alias or key differently refuses
    // the import (the transaction re-decides it under the lock).
    if let Some(reason) = peer_authority::pairing_conflict(workspace, alias, &offered_id) {
        writeln!(out, "{}", add::AddRefusal::Conflict { reason }.message())?;
        anyhow::bail!("peer add refused: a pairing on this host disagrees");
    }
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
            // What is filed under this alias **now** is judged here, before anything is
            // decided: a new key under the alias makes it stale. The identity of that write
            // is kept, so the empty-address clear after the pin removes this entry and
            // never a replacement written since.
            let stale_route =
                peer_authority::route_stamp(&workspace_p2p_reach_path(workspace), alias).ok();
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
                stale_route.as_deref(),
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
    stale_route: Option<&str>,
) -> Option<String> {
    let reach_path = workspace_p2p_reach_path(workspace);
    let Some(address) = address else {
        // The honest empty case **must still write** when an entry already
        // exists: whatever is filed under this alias was recorded against a
        // previous key's ticket, and a stale address must not outlive the
        // trust decision that justified it. It clears **that** entry only: one written
        // since (a pairing's replacement, a refresh) is somebody's newer decision and
        // survives, and the check and the clear are one roster-locked transaction.
        let cleared = match stale_route {
            Some(identity) => {
                peer_authority::clear_route_if(&reach_path, config_path, alias, peer_id, identity)
                    .and_then(|outcome| match outcome {
                        RouteClear::Cleared
                        | RouteClear::NothingFiled
                        | RouteClear::PairingRoute => Ok(()),
                        RouteClear::RouteChanged => Err(
                            "the address under it was replaced after the key was judged, and a \
                     replacement is not removed on the old judgement"
                                .to_owned(),
                        ),
                        RouteClear::KeyChanged => {
                            Err("the alias no longer pins the key that was just confirmed"
                                .to_owned())
                        }
                    })
            }
            // The route could not be read when the key was judged: nothing is known about
            // what is filed there now, so nothing is cleared (never an unconditional
            // fallback that could remove a pairing's or a refresh's newer route).
            None => {
                Err("the saved routes could not be read when the new key was judged".to_owned())
            }
        };
        return match cleared {
            Ok(()) => None,
            Err(error) => Some(format!(
                "The key is pinned, but a stale network address under {alias} could not be \
                 cleared ({error}). `rustain peer ping {alias}` will say this peer is not \
                 dialable rather than dial the old address."
            )),
        };
    };
    match peer_authority::record_route(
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
    let on_file = peer_authority::saved_routes_at(&workspace_p2p_reach_path(workspace))
        .store()
        .and_then(|store| store.peer(alias))
        .map(|reach| (reach.address.clone(), reach.paired));
    // Only a route a **current** pairing stands behind is the pairing's; the raw `paired`
    // bit of an earlier build's entry is not that authority, and such a route is
    // refreshed like any ordinary one.
    if on_file.as_ref().is_some_and(|(_, paired)| *paired)
        && peer_authority::is_paired(workspace, alias)
    {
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
    match peer_authority::record_route(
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
    alias: &str,
) -> Result<(PeerId, PeerAddress, crate::domain::models::RelayMode, bool), ping::PingRefusal> {
    resolve_ping(workspace, alias)
        .map(|(peer, address, relay, paired, _)| (peer, address, relay, paired))
}

/// Resolve an alias to the identity and address `peer ping` would use.
///
/// ⚠ Every refusal happens **here**, before anything is bound or dialed: an
/// unknown or unpinned alias must never produce a socket.
pub(crate) fn resolve_ping_target(
    workspace: &std::path::Path,
    alias: &str,
) -> Result<(PeerId, PeerAddress, crate::domain::models::RelayMode), ping::PingRefusal> {
    resolve_ping(workspace, alias).map(|(peer, address, relay, _, _)| (peer, address, relay))
}

/// The resolution with the revision of the saved route the address came from, read from
/// the same confirmed join as the address.
type Resolved = (
    PeerId,
    PeerAddress,
    crate::domain::models::RelayMode,
    bool,
    Option<String>,
);

fn resolve_ping(workspace: &std::path::Path, alias: &str) -> Result<Resolved, ping::PingRefusal> {
    // The alias resolves through the union of the operator roster and the pairings, with
    // the same decision as admission: an alias a pairing owns is as resolvable as a pin,
    // and one the owners disagree about, or a source that cannot be read, is a local
    // fault, never a guess.
    let peer_id = match peer_authority::resolve_alias(workspace, alias) {
        peer_authority::AliasResolution::Peer(peer_id) => peer_id,
        peer_authority::AliasResolution::UnknownAlias => {
            return Err(ping::PingRefusal::UnknownAlias);
        }
        peer_authority::AliasResolution::Unpinned => return Err(ping::PingRefusal::Unpinned),
        peer_authority::AliasResolution::Unresolved(reason) => {
            return Err(ping::PingRefusal::LocalFault { reason });
        }
    };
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
    let mut dial_map = peer_authority::dial_map(workspace, &relay_set);
    let paired = dial_map.is_pairing_route(&peer_id);
    let rev = dial_map.revision(&peer_id).map(str::to_owned);
    let address = match dial_map.remove(&peer_id) {
        Some(address) => address,
        None if dial_map.excluded_by_relay_set(alias) => {
            return Err(ping::PingRefusal::RelayNotConfigured);
        }
        // The pairing state could not be confirmed (or a ceremony's pin is not durably
        // committed): that is not "no reach on file", and nothing is dialed on it.
        None if dial_map.unconfirmed().is_some() => {
            return Err(ping::PingRefusal::LocalFault {
                reason: dial_map.unconfirmed().unwrap_or_default().to_owned(),
            });
        }
        None => return Err(ping::PingRefusal::NoReach),
    };
    Ok((peer_id, address, relay, paired, rev))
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
    alias: &str,
    request: PeerOwnerRequest,
    out: &mut impl std::io::Write,
) -> anyhow::Result<()> {
    use crate::adapters::cli::peer::probe;

    let probing = matches!(request, PeerOwnerRequest::Probe { .. });
    if let Err(refusal) = resolve_ping_target(workspace, alias) {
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
        // Only a pairing's own proof probe is answered this way, and a conversation answer is
        // none of a probe's: no CLI verb asks either.
        Ok(
            PeerOwnerOutcome::Proved { .. }
            | PeerOwnerOutcome::Handed { .. }
            | PeerOwnerOutcome::Unknown { .. }
            | PeerOwnerOutcome::Submitted { .. }
            | PeerOwnerOutcome::Events { .. },
        ) => {
            writeln!(
                out,
                "The running daemon answered unexpectedly. Nothing is claimed about the peer."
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
    if let Err(refusal) = resolve_ping_target(workspace, alias) {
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
/// daemon's own. Every request names an alias or an authority tuple; the route, pin and
/// relay come from the files on disk each time, so what a CLI process can cause here is
/// exactly what the operator's own roster already allows, no more. A request does not
/// take the writer lease, answers no dialog and opens no conversation: a probe is a
/// content-free challenge, and a ping is the ordinary signed frame whose delivery still
/// waits on the receiver's consent.
///
/// # One owner reconciler (R4)
///
/// Everything that registers, transfers, expires or withdraws a proof lease or an
/// ordinary route runs as an accepted unit of work on a task of its own, under the one
/// owner route lock, so a client that disconnects cancels its wait for a result and never
/// the work already accepted. Lock order is the owner lock, then the roster lock
/// (`p2p.json.lock`), then the transport's route lock; journal-only operations never take
/// the owner lock while holding the roster lock, and nothing holds the roster lock across
/// network proof I/O.
#[cfg(all(unix, feature = "p2p"))]
pub(crate) struct TransportOwner {
    core: std::sync::Arc<OwnerCore>,
}

/// The state every request of the owner shares (see [`TransportOwner`]).
#[cfg(all(unix, feature = "p2p"))]
struct OwnerCore {
    transport: std::sync::Arc<crate::adapters::iroh::IrohPeerTransport>,
    workspace: std::path::PathBuf,
    signer: crate::adapters::rap::AgentSigner,
    slots: tokio::sync::Semaphore,
    control: tokio::sync::Semaphore,
    /// The owner route lock: serializes every step that turns durable state into a live
    /// route (resolve, then stage) with route removal and lease transfer: a stage that
    /// resolved a pin before a revoke cannot resume and install its old resolution after
    /// the removal.
    reconcile: tokio::sync::Mutex<()>,
    /// Followers of conversation attempts, from a pool of their own: a long
    /// observation must never take a slot a revoke or a probe needs.
    observers: tokio::sync::Semaphore,
    /// The paired-conversation sender. `None` in every composition until slice 6
    /// (nothing can bind one outside tests), so `Converse` is refused and nothing
    /// is ever written to a peer by it.
    conversation: Option<std::sync::Arc<crate::adapters::rap::ConversationLink>>,
    /// The tuple whose ordinary route this owner installed for each peer, forgotten only
    /// after that route is withdrawn.
    installed: parking_lot::Mutex<std::collections::HashMap<PeerId, AuthorityTuple>>,
    /// Named points where a test holds a request still; empty outside test builds.
    holds: HoldTable,
}

/// The room link's way onto the daemon's transport (Story 28.1, AD-2803): one signed frame to
/// one room route, dialed for that frame alone.
///
/// This is the whole of what rooms add to the transport's surface. The route reaches
/// `send_room_frame` as an argument and is never stored: the pin list, the pairing journal,
/// the saved routes and the transport's own address table do not learn it. Only the room
/// module can make a [`crate::adapters::shared_room::RoomRoute`], so no other caller can use
/// that method.
#[cfg(all(unix, feature = "p2p"))]
pub struct IrohRoomTransport(pub std::sync::Arc<crate::adapters::iroh::IrohPeerTransport>);

#[cfg(all(unix, feature = "p2p"))]
#[async_trait::async_trait]
impl crate::adapters::shared_room::RoomTransport for IrohRoomTransport {
    async fn send_room(
        &self,
        route: &crate::adapters::shared_room::RoomRoute,
        envelope: crate::domain::models::AgentEnvelope<serde_json::Value>,
    ) -> Result<crate::domain::models::FrameVerdict, crate::domain::ports::PeerTransportError> {
        self.0.send_room_frame(route, envelope).await
    }
}

/// The relay a promoted pairing agreed with a peer, read from the files on each call.
#[cfg(all(unix, feature = "p2p"))]
pub struct WorkspacePairedRoutes {
    workspace: std::path::PathBuf,
}

#[cfg(all(unix, feature = "p2p"))]
impl WorkspacePairedRoutes {
    #[must_use]
    pub fn new(workspace: std::path::PathBuf) -> Self {
        Self { workspace }
    }
}

#[cfg(all(unix, feature = "p2p"))]
impl crate::adapters::shared_room::PairedRoutes for WorkspacePairedRoutes {
    fn paired_relay(&self, peer: &PeerId) -> Option<String> {
        // Exactly the pairing the union decision names, and the route that pairing agreed:
        // an operator pin or an unpromoted ceremony names no relay for a room.
        peer_authority::paired_with(&self.workspace, peer)?;
        let relay = crate::adapters::relay_config::load_workspace_relay_config(
            &crate::infrastructure::paths::workspace_relay_config_path(&self.workspace),
        )
        .mode();
        let relay_set = crate::adapters::relay_config::relay_url_set(&relay);
        let dial_map = peer_authority::dial_map(&self.workspace, &relay_set);
        if !dial_map.is_pairing_route(peer) {
            return None;
        }
        crate::domain::services::peer_reach_filter::relay_urls_of(dial_map.get(peer)?)
            .into_iter()
            .next()
    }
}

/// A grant's lease staged for one probe: what the probe needs of it.
#[cfg(all(unix, feature = "p2p"))]
struct StagedLease {
    grant: crate::domain::services::pairing::Grant,
    peer_id: PeerId,
    /// The canonical relay hosts the agreed route names.
    wanted: Vec<String>,
}

/// The clock leases expire on is the pairing journal's own, so the deadline a grant
/// carries and the reading a lease is judged by are the same boot and the same clock.
#[cfg(all(unix, feature = "p2p"))]
#[derive(Debug)]
struct JournalClock(Pairings);

#[cfg(all(unix, feature = "p2p"))]
impl crate::adapters::iroh::LeaseClock for JournalClock {
    fn now(&self) -> crate::domain::services::pairing::ClockReading {
        self.0.clock_reading()
    }
}

#[cfg(all(unix, feature = "p2p"))]
impl TransportOwner {
    pub(crate) fn new(
        transport: std::sync::Arc<crate::adapters::iroh::IrohPeerTransport>,
        workspace: std::path::PathBuf,
        signer: crate::adapters::rap::AgentSigner,
    ) -> Self {
        transport.use_lease_clock(std::sync::Arc::new(JournalClock(Pairings::for_workspace(
            &workspace,
        ))));
        // Every route and pairing-scoped relay this transport holds is compared with the
        // current authority at each use.
        transport.use_route_authority(std::sync::Arc::new(
            peer_authority::WorkspaceRouteAuthority::new(&workspace),
        ));
        // A transport bound with saved routes already holds the ordinary route of every
        // promoted pairing joined now (it was built from the same join): the owner
        // restores exactly those tuples, so `Ready` for a pairing installed before this
        // owner existed is answered from what is held, never as "not installed". A route
        // the transport carries under another revision, or none, is not restored; neither
        // is anything when the join cannot be confirmed.
        let installed: std::collections::HashMap<PeerId, AuthorityTuple> =
            peer_authority::promoted_tuples(&workspace)
                .into_iter()
                .flatten()
                .filter_map(|tuple| {
                    let peer = PeerId::parse(&tuple.peer).ok()?;
                    (transport.has_route(&peer)
                        && transport.route_rev(&peer).as_deref() == Some(tuple.route_rev.as_str()))
                    .then_some((peer, tuple))
                })
                .collect();
        Self {
            core: std::sync::Arc::new(OwnerCore {
                transport,
                workspace,
                signer,
                slots: tokio::sync::Semaphore::new(OWNER_MAX_CONCURRENT),
                control: tokio::sync::Semaphore::new(OWNER_CONTROL_SLOTS),
                reconcile: tokio::sync::Mutex::new(()),
                installed: parking_lot::Mutex::new(installed),
                observers: tokio::sync::Semaphore::new(OWNER_MAX_OBSERVERS),
                conversation: None,
                holds: HoldTable::new(),
            }),
        }
    }

    /// Whether this owner's transport carries the paired conversation (composed with it).
    pub(crate) fn carries_conversation(&self) -> bool {
        self.core.conversation.is_some()
    }

    /// Bind the paired-conversation sender (Story 26.3). Only the daemon's conversation
    /// composition calls this, and only when the operator's policy enabled conversation;
    /// without it the owner refuses every conversation request.
    #[must_use]
    pub fn with_conversation(
        mut self,
        link: std::sync::Arc<crate::adapters::rap::ConversationLink>,
    ) -> Self {
        std::sync::Arc::get_mut(&mut self.core)
            .expect("an owner that is not yet shared")
            .conversation = Some(link);
        self
    }
}

#[cfg(all(unix, feature = "p2p"))]
impl OwnerCore {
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
        let (peer, address, rev) = match self.resolve(alias).await {
            Ok(target) => target,
            Err(refusal) => {
                return refuse(rows::ping_refusal_text(alias, &refusal).replacen(
                    "Cannot ping",
                    "Cannot send to",
                    1,
                ));
            }
        };
        if let Err(error) = self.ensure_route(&peer, &address, rev.as_deref()).await {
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
}

#[cfg(all(unix, feature = "p2p"))]
impl OwnerCore {
    /// Where this alias is reached, from the files on disk right now, and the revision of
    /// the saved route that address came from (the identity a live route must carry to be
    /// reused).
    async fn resolve(
        &self,
        alias: &str,
    ) -> Result<(PeerId, PeerAddress, Option<String>), ping::PingRefusal> {
        let workspace = self.workspace.clone();
        let alias = alias.to_owned();
        tokio::task::spawn_blocking(move || {
            let (peer, address, _relay, _paired, rev) = resolve_ping(&workspace, &alias)?;
            Ok((peer, address, rev))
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
        let workspace = self.workspace.clone();
        let alias = alias.to_owned();
        tokio::task::spawn_blocking(move || {
            peer_authority::owner_route(&workspace, &alias) == peer_authority::OwnerRouting::Owner
        })
        .await
        .unwrap_or(false)
    }

    /// Whether the roster admits `peer` right now.
    async fn still_admitted(&self, peer: &PeerId) -> bool {
        let workspace = self.workspace.clone();
        let peer = peer.clone();
        tokio::task::spawn_blocking(move || {
            peer_authority::admission(&workspace, &peer)
                == crate::domain::services::peer_dial::PeerDialVerdict::Admit
        })
        .await
        .unwrap_or(true)
    }

    /// Persisted route to live route: stage it unless this transport already holds the
    /// route of **exactly** the saved revision `rev` for the peer. A live route of
    /// another revision (a predecessor's, the same key and equal bytes included) is
    /// replaced through the same registration path, never reused.
    async fn ensure_route(
        &self,
        peer: &PeerId,
        address: &PeerAddress,
        rev: Option<&str>,
    ) -> Result<(), crate::domain::ports::PeerTransportError> {
        let Some(rev) = rev else {
            // The saved route has no identity this owner can confirm: nothing is staged
            // or reused for it.
            return Err(crate::domain::ports::PeerTransportError::Unreachable(
                peer.clone(),
            ));
        };
        if self.transport.route_rev(peer).as_deref() != Some(rev) {
            // Logged: a pairing's handoff installs the route before anyone asks, so a
            // witness can tell "installed by the handoff" from "staged by this request".
            tracing::info!("the owner staged a route on demand");
            self.transport.stage_route_as(peer, address, rev).await?;
        }
        Ok(())
    }

    async fn probe(&self, alias: &str) -> PeerOwnerOutcome {
        use crate::adapters::cli::peer::probe::{ProbeReport, probe_refusal_text, probe_text};
        use crate::adapters::iroh::ProbeFailure;

        let reconcile = self.reconcile.lock().await;
        let (peer, address, rev) = match self.resolve(alias).await {
            Ok(target) => target,
            Err(refusal) => {
                return PeerOwnerOutcome::Refused {
                    reason: probe_refusal_text(alias, &refusal),
                };
            }
        };
        if let Err(error) = self.ensure_route(&peer, &address, rev.as_deref()).await {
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
        // shows reach through that relay only as an **observation** (the same relay when
        // the challenge was sent and when the answer arrived): a direct path, another
        // relay, or a path that moved meanwhile is reported as exactly that. An ordinary
        // peer is reported its observed path, with no path credited for an unstable one.
        // The transport re-judged the exact route after the stream was open and again when
        // the answer was in; what the answer is credited against is read **after** the
        // exchange, never carried over from before it, and only for the route it started on.
        let started_on = self.transport.route_generation(&peer);
        let report = match self.transport.probe(&peer).await {
            Ok(outcome) => {
                let paired = self.has_paired_route(alias).await;
                let agreed = self.transport.route_relays(&peer);
                if self.transport.route_generation(&peer) == started_on {
                    probe_reach_report(paired, &agreed, &outcome)
                } else {
                    ProbeReport::Unreachable {
                        reason: "the route changed while the probe was in flight".to_owned(),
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

    /// The live probe-only grant of `ceremony` and its **original** deadline, read from
    /// the journal now.
    async fn live_proof_grant(
        &self,
        ceremony: crate::domain::services::pairing::CeremonyId,
    ) -> Option<(
        crate::domain::services::pairing::Grant,
        crate::domain::services::pairing::Deadline,
    )> {
        let workspace = self.workspace.clone();
        tokio::task::spawn_blocking(move || {
            peer_authority::proving_lease(&workspace, &ceremony)
                .ok()
                .flatten()
        })
        .await
        .ok()
        .flatten()
    }

    /// Stage the proof lease of `tuple`, as accepted work that a disconnect cannot
    /// cancel: under the owner lock, the grant is reloaded **after** any wait for it
    /// and must still be exactly this tuple, and the lease carries the grant's own
    /// boot deadline (the transport re-checks it, under its own lock, against the clock
    /// as read then). The deadline watcher is armed by the transport before the lease is
    /// exposed to anything that can wait.
    async fn stage_lease(
        self: std::sync::Arc<Self>,
        tuple: AuthorityTuple,
    ) -> Result<StagedLease, PeerOwnerOutcome> {
        use crate::adapters::cli::peer::probe::{ProbeReport, probe_text};

        let refuse = |reason: &str| PeerOwnerOutcome::Refused {
            reason: reason.to_owned(),
        };
        let _reconcile = self.reconcile.lock().await;
        self.holds.hold("stage-lease-after-lock").await;
        let Some((grant, deadline)) = self.live_proof_grant(tuple.ceremony).await else {
            return Err(refuse(
                "No live pending pairing matches that request (it ended, expired or was \
                 revoked). Nothing was sent.",
            ));
        };
        if grant.tuple() != tuple {
            return Err(refuse(
                "The request does not match the pending pairing. Nothing was sent.",
            ));
        }
        let (Some(relay), Ok(peer_id)) = (grant.relay.as_deref(), PeerId::parse(&grant.remote))
        else {
            return Err(refuse(
                "The pending pairing names no relay to probe through. Nothing was sent.",
            ));
        };
        let address = match crate::adapters::iroh::relay_only_address(&grant.key.0, relay) {
            Ok(address) => address,
            Err(error) => {
                return Err(refuse(&format!("The pending route is unusable ({error}).")));
            }
        };
        let wanted = crate::domain::services::peer_reach_filter::relay_urls_of(&address);
        // A proof lease, not an ordinary route: nothing that sends, pings or dials for
        // the roster can read it, and it goes when the grant does (see `EndProof` and
        // `FinishProof`), pinned peer or not. It lasts what the grant has left on its
        // original deadline, so a retry does not renew it.
        if let Err(error) = self
            .transport
            .stage_proof_lease(&tuple, &peer_id, &address, deadline)
            .await
        {
            return Err(PeerOwnerOutcome::Rendered {
                text: probe_text(
                    &grant.alias,
                    &ProbeReport::Unreachable {
                        reason: error.to_string(),
                    },
                ),
                failed: true,
            });
        }
        // From here this host answers the peer's own probe too (once; a no-op after).
        self.transport.set_probe_gate(std::sync::Arc::new(
            crate::adapters::iroh::WorkspaceProbeGate::new(self.workspace.clone()),
        ));
        Ok(StagedLease {
            grant,
            peer_id,
            wanted,
        })
    }

    /// Probe the peer of a **probe-only** pairing grant (RR-262-32/34).
    ///
    /// What may be probed comes from the journal's grant for this exact tuple, not from
    /// the roster or the saved routes: the peer is in neither yet. The live route is
    /// staged from the grant's own key and relay, the reply must verify against that key,
    /// and the selected path must be observed as that relay, unchanged, when the challenge
    /// is sent and when the answer arrives (an observation, not proof of every byte's path); the grant
    /// is read again immediately before and after, so a revoke, expiry or replacement
    /// while the probe ran proves nothing. What comes back names the tuple it was
    /// proved for (a candidate for its route revision, not proof that revision is
    /// committed).
    async fn pair_probe(self: &std::sync::Arc<Self>, tuple: AuthorityTuple) -> PeerOwnerOutcome {
        use crate::adapters::cli::peer::probe::{ProbeReport, probe_text};
        use crate::adapters::iroh::ProbeFailure;

        let refuse = |reason: &str| PeerOwnerOutcome::Refused {
            reason: reason.to_owned(),
        };
        let staged =
            match tokio::spawn(std::sync::Arc::clone(self).stage_lease(tuple.clone())).await {
                Ok(Ok(staged)) => staged,
                Ok(Err(outcome)) => return outcome,
                Err(_) => return refuse("The transport owner could not stage the proof route."),
            };
        let StagedLease {
            grant,
            peer_id,
            wanted,
        } = staged;
        // The grant is read again, on the clock as it is now, immediately before the
        // probe: whatever waited (the owner lock, the staging) cannot probe for a pairing
        // that ended meanwhile.
        if !self
            .live_proof_grant(tuple.ceremony)
            .await
            .is_some_and(|(now, _)| now.tuple() == tuple)
        {
            return refuse(
                "The pending pairing ended before the probe was sent, so nothing was sent.",
            );
        }
        let report = match self
            .transport
            .proof_probe(&tuple.ceremony.0, &peer_id)
            .await
        {
            Ok(outcome) => match outcome.path {
                crate::domain::models::PathObservation::Relayed { host }
                    if wanted.contains(&host) =>
                {
                    // The grant must still be the one that was probed for.
                    let still = self.live_proof_grant(tuple.ceremony).await;
                    if still.as_ref().is_some_and(|(now, _)| now.tuple() == tuple) {
                        return PeerOwnerOutcome::Proved {
                            tuple: Box::new(tuple),
                            relay: host,
                            rtt_ms: u64::try_from(outcome.rtt.as_millis()).unwrap_or(u64::MAX),
                        };
                    }
                    return refuse(
                        "The pending pairing ended while the probe ran, so it proves nothing.",
                    );
                }
                path => ProbeReport::OffRoute {
                    expected: wanted.join(", "),
                    path,
                },
            },
            Err(ProbeFailure::NotAdmitted) => ProbeReport::NotAdmitted,
            Err(ProbeFailure::Busy) => ProbeReport::Busy,
            Err(ProbeFailure::Outstanding) => ProbeReport::Outstanding,
            Err(ProbeFailure::NoReply) => ProbeReport::NoReply,
            Err(ProbeFailure::Mismatch) => ProbeReport::Mismatch,
            Err(ProbeFailure::Unreachable(reason)) => ProbeReport::Unreachable { reason },
        };
        PeerOwnerOutcome::Rendered {
            text: probe_text(&grant.alias, &report),
            failed: true,
        }
    }

    /// The roster lock and one snapshot, taken on a blocking thread (the lock is a file
    /// lock and the caller may be a task).
    async fn hold_join(
        &self,
    ) -> Result<(peer_authority::RosterGuard, peer_authority::HeldJoin), String> {
        let workspace = self.workspace.clone();
        tokio::task::spawn_blocking(move || peer_authority::hold_join(&workspace))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())
    }

    /// Install the ordinary route of a **promoted** pairing in the running transport, as
    /// one atomic step under the owner lock the caller holds: the roster lock is taken
    /// with one barrier-confirmed snapshot, the pairing is judged current **on that
    /// snapshot** (exactly `expected`, or the alias's current one when none is named),
    /// and the route is installed and ownership transferred before the roster lock is
    /// released, so no manual mutation can cross the handoff. Nothing here waits on the
    /// network.
    async fn install_current(
        &self,
        expected: Option<&AuthorityTuple>,
        alias: &str,
    ) -> Result<AuthorityTuple, String> {
        let (guard, snapshot) = self.hold_join().await.map_err(|error| {
            format!(
                "The saved pairing state could not be confirmed ({error}); nothing was installed."
            )
        })?;
        self.holds.hold("install-after-snapshot").await;
        let (tuple, address) = match snapshot.pairing(expected, alias) {
            peer_authority::HeldPairing::Current { tuple, address } => (tuple, address),
            peer_authority::HeldPairing::Unknown(why) => {
                drop(guard);
                return Err(format!(
                    "Whether the pairing with {alias} stands could not be confirmed ({why}); \
                     nothing was installed."
                ));
            }
            peer_authority::HeldPairing::NotCurrent => {
                drop(guard);
                return Err(match expected {
                    Some(_) => format!(
                        "That pairing with {alias} is no longer current (it was replaced or \
                     revoked); nothing was installed."
                    ),
                    None => format!(
                        "{alias} has no confirmed pairing route on file; nothing was staged."
                    ),
                });
            }
        };
        let Ok(peer_id) = PeerId::parse(&tuple.peer) else {
            drop(guard);
            return Err("The pairing names no valid peer.".to_owned());
        };
        if let Err(error) = self
            .transport
            .stage_route_as(&peer_id, &address, &tuple.route_rev)
            .await
        {
            drop(guard);
            return Err(format!(
                "The route for {alias} could not be staged ({error})."
            ));
        }
        self.installed.lock().insert(peer_id, tuple.clone());
        // A host that has just paired answers probes from here on (once; a second
        // install is a no-op).
        self.transport.set_probe_gate(std::sync::Arc::new(
            crate::adapters::iroh::WorkspaceProbeGate::new(self.workspace.clone()),
        ));
        // The ownership transfer: the proof lease of exactly this tuple ends only after
        // the ordinary route is registered, and the relay both name stays on the endpoint.
        if expected.is_some() {
            self.transport.end_proof_lease(&tuple).await;
        }
        drop(guard);
        Ok(tuple)
    }

    /// The one handoff of a promoted pairing, for exactly `tuple`. A pairing that was
    /// replaced or revoked before this took the roster lock is refused and never
    /// acknowledged; one that wins the lock is installed and acknowledged, and a later
    /// revoke or replacement serializes afterwards and withdraws or replaces the route.
    async fn finish_proof(&self, tuple: AuthorityTuple) -> PeerOwnerOutcome {
        let _reconcile = self.reconcile.lock().await;
        let alias = tuple.alias.clone();
        match self.install_current(Some(&tuple), &alias).await {
            Ok(done) => {
                tracing::info!(
                    alias = %done.alias,
                    "pairing handed the ordinary route to the running transport"
                );
                PeerOwnerOutcome::Handed {
                    tuple: Box::new(done),
                }
            }
            Err(reason) => {
                // The pairing never became the ordinary route: its lease ends with it.
                self.transport.end_proof_lease(&tuple).await;
                PeerOwnerOutcome::Refused { reason }
            }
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
        let (peer, address, rev) = match self.resolve(alias).await {
            Ok(target) => target,
            Err(refusal) => {
                return PeerOwnerOutcome::Refused {
                    reason: rows::ping_refusal_text(alias, &refusal),
                };
            }
        };
        if let Err(error) = self.ensure_route(&peer, &address, rev.as_deref()).await {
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

    /// Serve one request (the slot pools bound what runs at once).
    async fn serve(self: &std::sync::Arc<Self>, request: PeerOwnerRequest) -> PeerOwnerOutcome {
        let pool = match request {
            PeerOwnerRequest::Probe { .. }
            | PeerOwnerRequest::Ping { .. }
            | PeerOwnerRequest::PairProbe { .. }
            | PeerOwnerRequest::Converse { .. } => &self.slots,
            PeerOwnerRequest::Observe { .. } => &self.observers,
            PeerOwnerRequest::StageRoute { .. }
            | PeerOwnerRequest::RemoveRoute { .. }
            | PeerOwnerRequest::EndProof { .. }
            | PeerOwnerRequest::FinishProof { .. }
            | PeerOwnerRequest::Ready { .. }
            | PeerOwnerRequest::RecordConsent { .. }
            | PeerOwnerRequest::ConversationState { .. } => &self.control,
        };
        let Ok(_slot) = pool.try_acquire() else {
            // An observation that did not run says nothing about what is installed.
            if matches!(request, PeerOwnerRequest::Ready { .. }) {
                return PeerOwnerOutcome::Unknown {
                    reason: "The transport owner is busy; whether it holds the route is not \
                             known."
                        .to_owned(),
                };
            }
            return PeerOwnerOutcome::Refused {
                reason: "The transport owner is busy with other requests. Nothing was sent; try \
                         again in a moment."
                    .to_owned(),
            };
        };
        match request {
            // The daemon's own owner answers this with its policy in hand
            // (`LazyPeerOwner`); a bare transport owner can only say whether it carries the
            // conversation link at all.
            PeerOwnerRequest::RecordConsent { .. } => PeerOwnerOutcome::Refused {
                reason: "only the daemon's own owner records a consent".to_owned(),
            },
            PeerOwnerRequest::ConversationState { .. } => {
                if self.conversation.is_some() {
                    PeerOwnerOutcome::Done
                } else {
                    PeerOwnerOutcome::Rendered {
                        text: CONVERSATION_NOT_COMPOSED.to_owned(),
                        failed: true,
                    }
                }
            }
            PeerOwnerRequest::Probe { alias } => self.probe(&alias).await,
            PeerOwnerRequest::PairProbe { tuple } => self.pair_probe(tuple).await,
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
                // Only a durable promoted pairing is reconciled: an alias with no
                // confirmed pairing route is not a thing this request can stage.
                match self.install_current(None, &alias).await {
                    Ok(_) => PeerOwnerOutcome::Done,
                    Err(reason) => PeerOwnerOutcome::Refused { reason },
                }
            }
            PeerOwnerRequest::EndProof { tuple } => {
                // Whether or not the peer is independently pinned: a proof lease is
                // never an ordinary route and goes with its grant, and only this
                // tuple's. A late end for another tuple is a no-op.
                let _reconcile = self.reconcile.lock().await;
                self.transport.end_proof_lease(&tuple).await;
                PeerOwnerOutcome::Done
            }
            PeerOwnerRequest::FinishProof { tuple } => self.finish_proof(tuple).await,
            PeerOwnerRequest::Ready { tuple } => {
                // Installation and observation are serialized: the owner lock (held), then
                // the roster lock with one barrier-confirmed snapshot. The tuple must be
                // the one the files make current **and** the one this owner installed.
                let _reconcile = self.reconcile.lock().await;
                let (guard, snapshot) = match self.hold_join().await {
                    Ok(held) => held,
                    Err(error) => {
                        return PeerOwnerOutcome::Unknown {
                            reason: format!(
                                "The saved pairing state could not be confirmed ({error})."
                            ),
                        };
                    }
                };
                let current = match snapshot.pairing(Some(&tuple), &tuple.alias) {
                    peer_authority::HeldPairing::Current { .. } => true,
                    peer_authority::HeldPairing::NotCurrent => false,
                    peer_authority::HeldPairing::Unknown(reason) => {
                        return PeerOwnerOutcome::Unknown {
                            reason: format!(
                                "The saved pairing state cannot decide that pairing ({reason}); \
                                 whether it is current is not known."
                            ),
                        };
                    }
                };
                // Installation is judged while the roster lock is still held: a writer cannot
                // land between "current" and "installed" and be reported as both.
                let held = current
                    && PeerId::parse(&tuple.peer).is_ok_and(|peer| {
                        self.installed.lock().get(&peer) == Some(&tuple)
                            && self.transport.has_route(&peer)
                    });
                self.holds.hold("ready-before-release").await;
                drop(guard);
                if held {
                    PeerOwnerOutcome::Handed {
                        tuple: Box::new(tuple),
                    }
                } else {
                    PeerOwnerOutcome::Refused {
                        reason: "The running daemon does not hold the ordinary route of that \
                                 pairing."
                            .to_owned(),
                    }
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
                        // Ownership is forgotten only after the withdrawal.
                        self.installed.lock().remove(&peer);
                        // The 26.2 revoke event, as this daemon sees it: pending
                        // conversation work from or for the peer is refused now.
                        if let Some(link) = &self.conversation {
                            link.peer_revoked(&peer).await;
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

#[cfg(all(unix, feature = "p2p"))]
#[async_trait::async_trait]
impl crate::adapters::daemon::server::PeerOwnerPort for TransportOwner {
    fn principal(&self) -> Option<PeerId> {
        Some(self.core.signer.identity().peer_id.clone())
    }

    async fn handle(&self, request: PeerOwnerRequest) -> PeerOwnerOutcome {
        let core = std::sync::Arc::clone(&self.core);
        match request {
            // Waits that a disconnect may cancel: a probe, a ping, and the wait for a
            // proof probe's result (its staging step is accepted work of its own).
            PeerOwnerRequest::Probe { .. }
            | PeerOwnerRequest::Ping { .. }
            | PeerOwnerRequest::PairProbe { .. } => core.serve(request).await,
            // Registration, transfer, expiry and withdrawal are accepted work: the
            // client's connection going away cancels its wait, never the work.
            _ => tokio::spawn(async move { core.serve(request).await })
                .await
                .unwrap_or_else(|_| PeerOwnerOutcome::Refused {
                    reason: "The transport owner's reconciler stopped before answering; \
                             re-read the pairing's state."
                        .to_owned(),
                }),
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
    // The pin, and the saved route the live route was staged from, are judged together on
    // the current authority: a replaced route (another revision) ends the batch even
    // when the key is the same.
    let current =
        tokio::task::spawn_blocking(move || peer_authority::admitted_route(&workspace, &presented))
            .await
            .unwrap_or(None);
    let Some(route) = current else {
        return false;
    };
    // A route with no saved identity (a CLI's own endpoint) has nothing to compare; one
    // staged from a saved route must be the current one.
    let same_revision = match (transport.route_rev(peer), route) {
        (None, _) => true,
        (Some(live), Some(current)) => live == current.rev,
        (Some(_), None) => false,
    };
    same_revision && route_at_start.is_some() && transport.route_generation(peer) == route_at_start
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
    let current = peer_authority::roster_at(config_path);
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
    if let Err(error) = peer_authority::pin(config_path, alias, key) {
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

/// What the receipt says when a daemon's peer transport came up without conversation and keeps
/// it so until it restarts.
pub(crate) const CONVERSATION_NOT_COMPOSED: &str = "this daemon brought its peer transport up \
    without conversation and does not compose it again: run `rustain daemon stop`, then \
    `rustain daemon start`, once";

/// Journal a revocation, then remove the peer. Durable-first.
///
/// The removal is one locked journal transaction ([`Pairings::revoke`]): the target is
/// resolved against the **union** of the operator roster and the pairing journal as it is
/// under the lock (never a snapshot taken before it, and the journal's own absence is
/// established under that lock), the fence is durable before anything is removed, and the
/// operator pin, the pairing's authority and its saved route go together. Success is
/// reported only after the fence and both removals are durable. A source that cannot be
/// read, or a target that names two peers, refuses and removes nothing.
pub(crate) async fn revoke_peer(
    workspace: &std::path::Path,
    _config_path: &std::path::Path,
    target: &str,
) -> PeerOutcome {
    let verdict = peer_authority::revoke_target(workspace, target);
    if let PeerRevokeVerdict::RefuseUnreadable { reason } = &verdict {
        return PeerOutcome {
            text: revoke::unreadable_text(reason),
            failed: true,
            event: None,
        };
    }
    if let PeerRevokeVerdict::Ambiguous { reason } = &verdict {
        return PeerOutcome {
            text: revoke::refused_text(reason),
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
    // The ceremonies this peer ever had, named before the revoke: their consent records are the
    // exact ones to retire. Unknown when the pairing record cannot be read.
    let owned_ceremonies = match &verdict {
        PeerRevokeVerdict::Remove {
            peer_id: Some(peer),
            ..
        } => Some(peer_authority::ceremonies_of(workspace, peer)),
        _ => None,
    };
    let journal = Pairings::for_workspace(workspace);
    let revoked = journal.revoke(target);
    // The consent records of the pairings that just ended go with them, durably and by name:
    // with no promoted grant they count for nothing, but a record that outlived its pairing
    // could be attributed to a later one by an edit of the workspace journal. Another peer's
    // records are never touched. When they cannot be taken out the revoke says so and fails
    // (it is safe to run again).
    // Ceremonies an earlier revoke left owed are the ledger's ended ones: retired by name too.
    let consent_ended = match owned_ceremonies {
        Some(Err(reason)) => Err(reason),
        owned => {
            let owned = owned.and_then(Result::ok).unwrap_or_default();
            match peer_authority::ended_ceremonies(workspace) {
                Ok(ended) => {
                    let named: Vec<_> = owned
                        .iter()
                        .chain(ended.iter())
                        .map(|(ceremony, _)| *ceremony)
                        .collect();
                    let mut keys: Vec<_> = owned.iter().map(|(_, key)| *key).collect();
                    keys.dedup();
                    peer_authority::end_revoked_consent(workspace, &named, &keys)
                }
                Err(reason) => Err(reason),
            }
        }
    };
    let mut outcome = match revoked {
        Ok(RevokeOutcome::Removed {
            alias,
            peer,
            operator_pin,
            pairing,
        }) => {
            // A target that appeared after the first look (a crashed commit finished by
            // the recovery of this very revoke's predecessors) is removed too, and is
            // recorded like any other revocation.
            if event.is_none() {
                event = record_revocation(workspace, &alias, &peer).await.ok();
            }
            // Both owners are gone, so admission already refuses; now this host's own
            // route and warm connection go too.
            let mut text = rows::revocation_text(&alias, peer.as_ref());
            // An operator-only revoke (no pairing state involved) keeps the text it always
            // had, byte for byte; the line is added only when a pairing was.
            match (operator_pin, pairing) {
                (_, false) if operator_pin => {}
                (true, true) => text.push_str("\nRemoved: the operator pin and the pairing."),
                (false, true) => {
                    text.push_str("\nRemoved: the pairing (no operator pin was recorded for it).")
                }
                (false, false) => text.push_str("\nRemoved: the held earlier pairing."),
                (true, false) => unreachable!("handled by the first arm"),
            }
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
        Ok(RevokeOutcome::Completed { alias, peer }) => {
            let mut text = format!(
                "Completed the removal an earlier `peer revoke` of {alias} left owed. {}",
                rows::revocation_text(&alias, peer.as_ref())
            );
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
        Ok(RevokeOutcome::Refused(reason)) => PeerOutcome {
            text: revoke::refused_text(&reason),
            failed: true,
            event: None,
        },
        Err(error) => {
            // The fence may be recorded and the removal still owed: a revoke that did not
            // finish is a failure whichever half stands, so the exit status says so and the
            // same command finishes it.
            let still_named = matches!(
                peer_authority::revoke_target(workspace, target),
                PeerRevokeVerdict::Remove { .. } | PeerRevokeVerdict::RefuseUnreadable { .. }
            );
            let text = if still_named {
                format!(
                    "The revocation could not be completed ({error}). The peer may STILL be \
                     admitted; the fence, if it was recorded, refuses it as soon as the state \
                     can be read. Re-run `rustain peer revoke {target}` once the files are \
                     writable."
                )
            } else {
                format!(
                    "The revocation is NOT complete ({error}). The peer is no longer admitted, \
                     but part of the removal is still owed. Re-run `rustain peer revoke \
                     {target}` to finish it; the next pairing command settles it too."
                )
            };
            PeerOutcome {
                text,
                failed: true,
                event,
            }
        }
    };
    if let Err(reason) = consent_ended {
        outcome.failed = true;
        outcome.text.push_str(&format!(
            "\nThe conversation consent records of ended pairings could not be taken out \
             ({reason}). They count for nothing while no pairing stands, and the next pairing \
             with that peer ends them or does not go on; run `rustain peer revoke {target}` \
             again once the files are writable."
        ));
    }
    outcome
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
    let addresses = peer_authority::saved_routes_at(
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
                &peer_authority::effective_peers(&workspace).into_roster(),
                list::listen_flag(&config_path),
                &relay,
                json,
                &mut buffer,
            );
            handler::show_peer_message(state, render_or_error(rendered, buffer));
        }
        PeerCommandArgs::Show { alias } => {
            let mut buffer = Vec::new();
            let peers = peer_authority::effective_peers(&workspace);
            let rendered = show::render_peer_show(&alias, &peers, &relay, &mut buffer);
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
    let config = peer_authority::roster_at(&config_path);
    // D15 — filter before the card is raised: the operator must be shown what
    // this host would actually dial, and a hostile bundle must never get as far
    // as a keypress.
    let reach = match imported_reach(&ticket.addresses, &offered_id, allow_local_addresses) {
        Ok(reach) => reach,
        Err(refusal) => return handler::show_peer_message(state, refusal.message()),
    };
    // Question 47, option A: a pairing that names this alias or key differently refuses
    // the import before a card is raised.
    if let Some(reason) = peer_authority::pairing_conflict(&workspace, alias, &offered_id) {
        return handler::show_peer_message(
            state,
            crate::adapters::cli::peer::add::AddRefusal::Conflict { reason }.message(),
        );
    }
    match peer_import_verdict(alias, &ticket.offered_key, &config) {
        // Ruling P7 — an already-pinned key whose address changed gets a
        // reach-only refresh card. ⛔ Not a re-pin: the key is not up for
        // decision, and the card says so.
        PeerImportVerdict::AlreadyPinned => {
            let on_file = peer_authority::saved_routes_at(&workspace_p2p_reach_path(&workspace))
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
        match peer_authority::record_route(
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
    // The entry filed under this alias when the key was decided is the stale one: its
    // identity is kept so the empty-address clear never removes a later write.
    let stale_route =
        peer_authority::route_stamp(&workspace_p2p_reach_path(&workspace), &pending.alias).ok();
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
        stale_route.as_deref(),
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

/// Where a test holds an owner request still. Outside test builds it holds nothing.
#[cfg(all(unix, feature = "p2p", not(test)))]
struct HoldTable;

#[cfg(all(unix, feature = "p2p", not(test)))]
impl HoldTable {
    const fn new() -> Self {
        Self
    }

    #[inline]
    async fn hold(&self, _name: &'static str) {}
}

#[cfg(all(test, unix, feature = "p2p"))]
#[derive(Default)]
struct HoldTable(
    parking_lot::Mutex<
        std::collections::HashMap<&'static str, std::sync::Arc<crate::adapters::iroh::PausePoint>>,
    >,
);

#[cfg(all(test, unix, feature = "p2p"))]
impl HoldTable {
    fn new() -> Self {
        Self::default()
    }

    async fn hold(&self, name: &'static str) {
        let point = self.0.lock().remove(name);
        if let Some(point) = point {
            point.reached.notify_one();
            point.resume.notified().await;
        }
    }
}

#[cfg(all(test, unix, feature = "p2p"))]
impl TransportOwner {
    /// Hold the next request that reaches `name` until the test lets it go.
    fn hold_at(&self, name: &'static str) -> std::sync::Arc<crate::adapters::iroh::PausePoint> {
        let point = std::sync::Arc::new(crate::adapters::iroh::PausePoint::default());
        self.core.holds.0.lock().insert(name, point.clone());
        point
    }
}

/// What one authenticated probe answer is reported as (R7): a relay is credited only for a
/// **stable observation** (the selected path was the same when the challenge was sent
/// and when the answer arrived), and a paired peer only for its agreed relay. An unstable
/// observation credits no path, for a paired and an unpaired peer alike. The observation
/// is not proof of the path of every byte.
#[cfg(feature = "p2p")]
pub(crate) fn probe_reach_report(
    paired: bool,
    agreed: &[String],
    outcome: &crate::adapters::iroh::ProbeOutcome,
) -> crate::adapters::cli::peer::probe::ProbeReport {
    use crate::adapters::cli::peer::probe::ProbeReport;
    use crate::domain::models::PathObservation;
    let rtt_ms = outcome.rtt.as_millis();
    if !outcome.path_stable {
        return if paired {
            ProbeReport::PathUnknown {
                expected: agreed.join(", "),
            }
        } else {
            ProbeReport::ReachedPathUnstable { rtt_ms }
        };
    }
    if !paired {
        return ProbeReport::Reached {
            rtt_ms,
            path: outcome.path.clone(),
        };
    }
    match &outcome.path {
        PathObservation::Relayed { host } if agreed.contains(host) => ProbeReport::Reached {
            rtt_ms,
            path: outcome.path.clone(),
        },
        path => ProbeReport::OffRoute {
            expected: agreed.join(", "),
            path: path.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::peer_authority::PairJournal;
    use crate::adapters::peer_authority::raw::p2p_config::{
        load_workspace_p2p_config, pin_peer_in_workspace_config, remove_peer_from_workspace_config,
    };
    use crate::adapters::peer_authority::raw::p2p_reach::record_peer_reach;

    /// R5-262-03: an empty-address import whose initial read of the saved routes failed
    /// clears **nothing** (there is no unconditional fallback that could remove a newer
    /// route); with the identity it judged and an unchanged route it clears exactly that
    /// entry, and a changed identity refuses.
    #[test]
    fn an_empty_import_whose_read_failed_clears_nothing_and_a_changed_revision_survives() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = workspace_p2p_config_path(dir.path());
        let reach = workspace_p2p_reach_path(dir.path());
        std::fs::create_dir_all(reach.parent().expect("parent")).expect("dir");
        let address = PeerAddress::from_bytes(b"x".to_vec()).expect("address");
        crate::adapters::peer_authority::raw::p2p_reach::legacy_paired_entry(
            &reach, "srv", &address, 1,
        );
        let peer = crate::domain::models::PeerTicket::mint(
            &ed25519_dalek::SigningKey::from_bytes(&[2; 32]),
            Vec::new(),
            i64::MAX,
            None,
        )
        .expect("ticket")
        .offered_key
        .peer_id()
        .expect("peer id");
        let identity =
            crate::adapters::peer_authority::raw::p2p_reach::route_identity(&reach, "srv")
                .expect("read");
        assert_ne!(identity, "none");
        pin_peer_in_workspace_config(&config, "srv", &test_key(2)).expect("the confirmed key");
        // The read failed when the key was judged: nothing is cleared.
        let problem = write_imported_reach(dir.path(), &config, "srv", &peer, None, None);
        assert!(problem.is_some_and(|text| text.contains("could not be read")));
        assert_eq!(
            crate::adapters::peer_authority::raw::p2p_reach::route_identity(&reach, "srv")
                .expect("read"),
            identity,
            "an unconditional clear removed the entry"
        );
        // A route replaced since the key was judged survives a clear judged on the old one.
        crate::adapters::peer_authority::raw::p2p_reach::legacy_paired_entry(
            &reach, "srv", &address, 2,
        );
        let problem =
            write_imported_reach(dir.path(), &config, "srv", &peer, None, Some(&identity));
        assert!(
            problem.is_some_and(|text| text.contains("replaced after the key was judged")),
            "a refused clear on a changed route is reported, not swallowed"
        );
        assert_ne!(
            crate::adapters::peer_authority::raw::p2p_reach::route_identity(&reach, "srv")
                .expect("read"),
            "none",
            "a successor's route was cleared by a stale judgement"
        );
        // The alias pins another key than the one this import confirmed: nothing is cleared
        // and the operator is told.
        let current =
            crate::adapters::peer_authority::raw::p2p_reach::route_identity(&reach, "srv")
                .expect("read");
        remove_peer_from_workspace_config(&config, "srv").expect("unpin");
        pin_peer_in_workspace_config(&config, "srv", &test_key(3)).expect("another key");
        let problem = write_imported_reach(dir.path(), &config, "srv", &peer, None, Some(&current));
        assert!(
            problem.is_some_and(|text| text.contains("no longer pins the key")),
            "a clear for a key the alias no longer pins was silent"
        );
        assert_eq!(
            crate::adapters::peer_authority::raw::p2p_reach::route_identity(&reach, "srv")
                .expect("read"),
            current,
            "the entry of an alias that names another key was cleared"
        );
        remove_peer_from_workspace_config(&config, "srv").expect("unpin");
        pin_peer_in_workspace_config(&config, "srv", &test_key(2)).expect("the confirmed key");
        // Control: judged on the current identity, the clear happens.
        let now = crate::adapters::peer_authority::raw::p2p_reach::route_identity(&reach, "srv")
            .expect("read");
        assert!(
            write_imported_reach(dir.path(), &config, "srv", &peer, None, Some(&now)).is_none()
        );
        assert!(
            crate::adapters::peer_authority::raw::p2p_reach::route_identity(&reach, "srv")
                .expect("read")
                .starts_with("tomb:")
        );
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
    /// route; when the pairing journal cannot be read the revoke refuses and
    /// removes nothing.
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
                let intent = journal.stage_commit(&ceremony(1)).unwrap();
                // The crash: route staged, pin not yet published.
                let lock =
                    crate::adapters::peer_authority::raw::p2p_config::P2pConfigWriteLock::acquire(
                        &config_path,
                    )
                    .unwrap();
                crate::adapters::peer_authority::raw::p2p_reach::stage_paired_reach_locked(
                    &reach_path,
                    "srv",
                    &crate::adapters::iroh::relay_only_address(&key_bytes(3).0, RELAY).unwrap(),
                    1,
                    &intent.route_new,
                    &lock,
                )
                .unwrap();
                drop(lock);
                let saved = |path: &std::path::Path| {
                    crate::adapters::peer_authority::raw::p2p_reach::load_workspace_p2p_reach(path)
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
                if unreadable_journal {
                    // A revoke that cannot read the pairing journal refuses and writes
                    // nothing: it never guesses what it would be removing.
                    assert!(outcome.failed, "{}", outcome.text);
                    assert!(saved(&reach_path), "a refused revoke removed the route");
                } else {
                    assert!(!outcome.failed, "{}", outcome.text);
                    assert!(!saved(&reach_path), "the route survived");
                }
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
                resolve_ping_route(workspace.path(), "srv").expect("resolves");
            assert!(paired, "a paired route resolves as paired");

            // A refresh naming the same key must not turn it into an ordinary route.
            let other = crate::adapters::iroh::relay_only_address(
                &key_bytes(3).0,
                "https://elsewhere.example/",
            )
            .unwrap();
            let peer = PeerId::from_public_key(&key_bytes(3).0).unwrap();
            crate::adapters::peer_authority::raw::p2p_reach::record_peer_reach(
                &reach_path,
                &config_path,
                "srv",
                &peer,
                &other,
                2,
            )
            .unwrap();
            let (_, after, _, still_paired) =
                resolve_ping_route(workspace.path(), "srv").expect("resolves");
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
                crate::adapters::peer_authority::raw::p2p_reach::owner_routing(
                    workspace.path(),
                    alias,
                )
            };
            assert_eq!(
                owner("srv"),
                crate::adapters::peer_authority::OwnerRouting::Owner
            );

            let outcome = revoke_peer(workspace.path(), &config_path, "srv").await;
            assert!(!outcome.failed, "{}", outcome.text);
            assert!(
                !journal.is_paired("srv"),
                "the pairing ended with the revoke"
            );
            assert_eq!(
                owner("srv"),
                crate::adapters::peer_authority::OwnerRouting::Ordinary,
                "no route authority remains"
            );

            // The same alias and key, put back by hand: no old relay exception.
            pin_peer_in_workspace_config(&config_path, "srv", &test_key(3)).unwrap();
            let map = crate::adapters::peer_authority::raw::p2p_reach::peer_dial_map_from_workspace(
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

    /// U262-03: a key-only import (no address) that confirms an alias and key a pairing
    /// already owns pins it as the operator's own (two owners) and leaves the pairing's live
    /// route: it is that peer's route, not a stale address of an earlier key. Both the CLI
    /// and the attached composer finish an import through `write_imported_reach`.
    #[cfg(feature = "p2p")]
    #[tokio::test]
    async fn a_key_only_import_for_a_pairing_only_alias_leaves_the_pairings_live_route() {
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
            assert!(
                peer_authority::is_paired(workspace.path(), "srv"),
                "premise"
            );
            let peer = PeerId::from_public_key(&key_bytes(3).0).unwrap();
            let paired_route = |path: &std::path::Path| {
                crate::adapters::peer_authority::raw::p2p_reach::load_workspace_p2p_reach(path)
                    .store()
                    .is_some_and(|store| store.peer("srv").is_some_and(|reach| reach.paired))
            };
            assert!(paired_route(&reach_path), "premise: the pairing's route");
            // What the import judged before it decided anything.
            let stamp = peer_authority::route_stamp(&reach_path, "srv").ok();
            let outcome =
                record_pin(workspace.path(), &config_path, "srv", &test_key(3), &peer).await;
            assert!(!outcome.failed, "{}", outcome.text);
            let problem = write_imported_reach(
                workspace.path(),
                &config_path,
                "srv",
                &peer,
                None,
                stamp.as_deref(),
            );
            assert_eq!(problem, None);
            assert!(
                paired_route(&reach_path),
                "a key-only import cleared the pairing's live route as stale"
            );
            assert!(peer_authority::is_paired(workspace.path(), "srv"));
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// U262-05: an alias that names two different peers is refused by the command before a
    /// revocation is recorded or anything is written; the full key of one resolves it.
    #[cfg(feature = "p2p")]
    #[tokio::test]
    async fn an_alias_naming_two_peers_is_refused_before_anything_is_recorded() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            const RELAY: &str = "https://relay.example/";
            let workspace = tempfile::tempdir().expect("workspace");
            let config_path = workspace_p2p_config_path(workspace.path());
            let journal = PairJournal::for_workspace(workspace.path());
            journal
                .begin_pending_routed(ceremony(1), "srv", key_bytes(3), Some(RELAY.into()))
                .unwrap();
            journal.commit(&ceremony(1)).unwrap();
            pin_peer_in_workspace_config(&config_path, "srv", &test_key(9)).unwrap();
            let ledger = std::fs::read(crate::infrastructure::paths::workspace_p2p_pairing_path(
                workspace.path(),
            ))
            .unwrap();
            let roster = std::fs::read(&config_path).unwrap();
            let refused = revoke_peer(workspace.path(), &config_path, "srv").await;
            assert!(
                refused.failed && refused.event.is_none(),
                "{}",
                refused.text
            );
            assert!(
                refused.text.contains("more than one peer"),
                "{}",
                refused.text
            );
            assert_eq!(
                ledger,
                std::fs::read(crate::infrastructure::paths::workspace_p2p_pairing_path(
                    workspace.path()
                ))
                .unwrap()
            );
            assert_eq!(roster, std::fs::read(&config_path).unwrap());
            let by_key = test_key(9).peer_id().unwrap();
            let done = revoke_peer(workspace.path(), &config_path, by_key.as_str()).await;
            assert!(!done.failed, "{}", done.text);
            assert!(peer_authority::is_paired(workspace.path(), "srv"));
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// U262-04: a revoke that fenced and could not finish is a failed command (the exit
    /// status says so), and running it again completes it; only then is there nothing left.
    #[cfg(feature = "p2p")]
    #[tokio::test]
    async fn a_partial_revoke_fails_the_command_and_its_retry_completes_it() {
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
            let routes = std::fs::read(&reach_path).unwrap();
            std::fs::write(&reach_path, "{ not json").unwrap();
            let first = revoke_peer(workspace.path(), &config_path, "srv").await;
            assert!(
                first.failed,
                "a partial revoke exited successfully: {}",
                first.text
            );
            assert!(
                first.text.contains("NOT complete") || first.text.contains("STILL"),
                "{}",
                first.text
            );
            let again = revoke_peer(workspace.path(), &config_path, "srv").await;
            assert!(again.failed, "{}", again.text);
            std::fs::write(&reach_path, routes).unwrap();
            let done = revoke_peer(workspace.path(), &config_path, "srv").await;
            assert!(!done.failed, "{}", done.text);
            assert!(done.text.contains("Completed"), "{}", done.text);
            let nothing = revoke_peer(workspace.path(), &config_path, "srv").await;
            assert_eq!(nothing.text, revoke::nothing_recorded_text("srv"));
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
    use crate::adapters::peer_authority::PairJournal;
    use crate::adapters::peer_authority::raw::p2p_config::remove_peer_from_workspace_config;
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::*;
    use crate::adapters::daemon::server::PeerOwnerPort as _;
    use crate::adapters::iroh::{IrohPeerTransport, WorkspaceProbeGate};
    use crate::adapters::peer_authority::raw::p2p_config::pin_peer_in_workspace_config;
    use crate::adapters::peer_authority::raw::p2p_reach::record_peer_reach;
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

    /// RR-262-32/34: the proof probe is for a **live probe-only grant** and for the exact
    /// peer and generation it records. An unknown or merely pending ceremony, a request
    /// naming another peer or generation, and a grant that has ended are all refused
    /// before anything is staged or sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_proof_probe_needs_a_live_probe_only_grant_that_matches_the_request() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            use crate::domain::services::pairing::Hex;
            let a = host(1).await;
            let owner = a.owner(1);
            let journal = PairJournal::for_workspace(a.dir.path());
            let key = Hex(signing(2).verifying_key().to_bytes());
            let b_id = pin(2).peer_id().expect("peer id");
            let ceremony = Hex([7_u8; 16]);
            let ask =
                |ceremony: &Hex<16>, peer: &str, generation: u64| PeerOwnerRequest::PairProbe {
                    tuple: AuthorityTuple {
                        ceremony: *ceremony,
                        generation,
                        alias: "agent-b".to_owned(),
                        peer: peer.to_owned(),
                        relay: "https://relay.example/".to_owned(),
                        route_rev: "unknown".to_owned(),
                    },
                };
            let refused = |outcome: PeerOwnerOutcome| match outcome {
                PeerOwnerOutcome::Refused { reason } => reason,
                other => panic!("expected a refusal, got {other:?}"),
            };
            // No such ceremony.
            let reason = refused(owner.handle(ask(&ceremony, b_id.as_str(), 0)).await);
            assert!(reason.contains("No live pending pairing"), "{reason}");
            // Recorded, but not yet probe-only (the local yes and both votes are pending).
            journal
                .begin_pending_routed(
                    ceremony,
                    "agent-b",
                    key,
                    Some("https://relay.example/".to_owned()),
                )
                .expect("pending");
            let reason = refused(owner.handle(ask(&ceremony, b_id.as_str(), 0)).await);
            assert!(reason.contains("No live pending pairing"), "{reason}");
            // Probe-only, but the request names another peer or generation.
            let grant = journal
                .begin_proving(&ceremony)
                .expect("proving")
                .expect("roster accepts");
            let other = pin(9).peer_id().expect("peer id");
            let exact = |peer: &str, generation: u64| PeerOwnerRequest::PairProbe {
                tuple: AuthorityTuple {
                    peer: peer.to_owned(),
                    generation,
                    ..grant.tuple()
                },
            };
            for (peer, generation) in [
                (other.as_str().to_owned(), grant.generation),
                (b_id.as_str().to_owned(), grant.generation + 1),
            ] {
                let reason = refused(owner.handle(exact(&peer, generation)).await);
                assert!(reason.contains("does not match"), "{reason}");
            }
            // The proposed route revision is part of the request: another is refused too.
            let reason = refused(
                owner
                    .handle(PeerOwnerRequest::PairProbe {
                        tuple: AuthorityTuple {
                            route_rev: "another-revision".to_owned(),
                            ..grant.tuple()
                        },
                    })
                    .await,
            );
            assert!(reason.contains("does not match"), "{reason}");
            assert!(!a.transport.has_route(&b_id), "nothing was staged");
            // The grant ended: the same, correct request is refused.
            journal.cancel(&ceremony).expect("end");
            let reason = refused(owner.handle(exact(b_id.as_str(), grant.generation)).await);
            assert!(reason.contains("No live pending pairing"), "{reason}");
            assert!(!a.transport.has_route(&b_id));
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// A promoted pairing for `alias` with the peer of host `seed`, and a probe-only
    /// proof lease for the same ceremony on `owner`'s transport, as a probe leaves them.
    async fn promoted_with_lease(
        a: &Host,
        owner: &TransportOwner,
        alias: &str,
        seed: u8,
        relay: &str,
    ) -> (AuthorityTuple, PeerId) {
        use crate::domain::services::pairing::Hex;
        let journal = PairJournal::for_workspace(a.dir.path());
        let ceremony = Hex([5_u8; 16]);
        let key = Hex(signing(seed).verifying_key().to_bytes());
        journal
            .begin_pending_routed(ceremony, alias, key, Some(relay.to_owned()))
            .expect("pending");
        let grant = journal
            .begin_proving(&ceremony)
            .expect("proving")
            .expect("roster accepts");
        let peer = pin(seed).peer_id().expect("peer id");
        let (_, deadline) = owner
            .core
            .live_proof_grant(ceremony)
            .await
            .expect("a live probe-only grant");
        let address = crate::adapters::iroh::relay_only_address(&key.0, relay).expect("address");
        a.transport
            .stage_proof_lease(&grant.tuple(), &peer, &address, deadline)
            .await
            .expect("lease");
        assert!(a.transport.has_proof_route(&peer));
        assert_eq!(
            journal
                .promote(&PairJournal::proof_for(&grant))
                .expect("promoted"),
            crate::domain::services::pairing::GrantState::Committed
        );
        (grant.tuple(), peer)
    }

    /// R3-262-01: the handoff installs the promoted pairing's ordinary route in the
    /// running transport and only then ends the proof lease, so the relay this host
    /// receives through is never withdrawn in between: the route is live, the lease is
    /// gone, and the relay is still on the endpoint, with no probe, ping or restart
    /// staging anything first. Ending the lease alone (the old step) leaves the host
    /// with neither.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_promotion_hands_the_ordinary_route_to_the_running_owner_before_the_lease_ends() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let relay = "https://relay.example/";
            let a = host(1).await;
            let owner = a.owner(1);
            let (tuple, peer) = promoted_with_lease(&a, &owner, "agent-b", 2, relay).await;
            assert!(
                !a.transport.has_route(&peer),
                "premise: no ordinary route yet"
            );
            let outcome = owner
                .handle(PeerOwnerRequest::FinishProof {
                    tuple: tuple.clone(),
                })
                .await;
            assert!(
                matches!(&outcome, PeerOwnerOutcome::Handed { tuple: acknowledged } if **acknowledged == tuple),
                "{outcome:?}"
            );
            assert!(
                a.transport.has_route(&peer),
                "the ordinary route was not installed by the handoff"
            );
            assert!(
                !a.transport.has_proof_route(&peer),
                "the lease outlived its grant"
            );
            assert_eq!(a.transport.route_relays(&peer), [relay]);
            assert!(
                a.transport.relay_registered(relay).await,
                "the relay this host receives through was withdrawn by the handoff"
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R3-262-01 / R4: `FinishProof` holds the roster lock from the exact durable joined
    /// snapshot through the installation and the ownership transfer. A revoke (or a
    /// replacement's promotion) that arrives meanwhile waits for it, and so serializes
    /// **after** the handoff: the handoff is acknowledged for the tuple it installed, and
    /// the revoke then withdraws the route.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_finish_proof_holds_the_roster_lock_through_installation_so_a_revoke_cannot_cross_it()
    {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let relay = "https://relay.example/";
            let a = host(1).await;
            let owner = Arc::new(a.owner(1));
            let (tuple, peer) = promoted_with_lease(&a, &owner, "agent-b", 2, relay).await;
            let pause = owner.hold_at("install-after-snapshot");
            let finishing = {
                let (owner, tuple) = (Arc::clone(&owner), tuple.clone());
                tokio::spawn(
                    async move { owner.handle(PeerOwnerRequest::FinishProof { tuple }).await },
                )
            };
            pause.reached.notified().await;
            // The handoff has its snapshot and is about to install. A revoke now needs the
            // roster lock it holds.
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let workspace = a.dir.path().to_path_buf();
            std::thread::spawn(move || {
                let outcome = PairJournal::for_workspace(&workspace).revoke("agent-b");
                let _ = done_tx.send(outcome);
            });
            assert!(
                done_rx
                    .recv_timeout(std::time::Duration::from_millis(300))
                    .is_err(),
                "a revoke crossed the handoff"
            );
            pause.resume.notify_one();
            let outcome = finishing.await.expect("join");
            assert!(
                matches!(&outcome, PeerOwnerOutcome::Handed { tuple: done } if **done == tuple),
                "{outcome:?}"
            );
            // The revoke ran after it, and withdraws what the handoff installed.
            let revoked = done_rx
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("the revoke finishes once the handoff has");
            assert!(
                matches!(revoked, Ok(RevokeOutcome::Removed { .. })),
                "{revoked:?}"
            );
            assert!(
                a.transport.has_route(&peer),
                "premise: the handoff installed it"
            );
            assert!(matches!(
                owner
                    .handle(PeerOwnerRequest::RemoveRoute {
                        peer: peer.as_str().to_owned(),
                    })
                    .await,
                PeerOwnerOutcome::Done
            ));
            assert!(!a.transport.has_route(&peer));
            assert!(
                matches!(
                    owner.handle(PeerOwnerRequest::Ready { tuple }).await,
                    PeerOwnerOutcome::Refused { .. }
                ),
                "a withdrawn route was reported ready"
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R3-262-01: a tuple that a revoke or a same-peer replacement got to first is refused
    /// and **never acknowledged**; the successor's own handoff is acknowledged for the
    /// successor's tuple alone and installs the successor's route.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_handoff_for_a_revoked_or_replaced_tuple_is_refused_and_never_acknowledged() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            use crate::domain::services::pairing::Hex;
            let relay = "https://relay.example/";
            for how in ["revoke", "replace"] {
                let a = host(1).await;
                let owner = a.owner(1);
                let (tuple, peer) = promoted_with_lease(&a, &owner, "agent-b", 2, relay).await;
                let journal = PairJournal::for_workspace(a.dir.path());
                if how == "revoke" {
                    journal.revoke("agent-b").expect("revoke");
                } else {
                    journal
                        .begin_pending_routed(
                            Hex([6_u8; 16]),
                            "agent-b",
                            Hex(signing(2).verifying_key().to_bytes()),
                            Some(relay.to_owned()),
                        )
                        .expect("pending");
                    assert_eq!(
                        journal.commit(&Hex([6_u8; 16])).expect("replaced"),
                        crate::domain::services::pairing::GrantState::Committed
                    );
                }
                let outcome = owner
                    .handle(PeerOwnerRequest::FinishProof {
                        tuple: tuple.clone(),
                    })
                    .await;
                assert!(
                    matches!(outcome, PeerOwnerOutcome::Refused { .. }),
                    "{how}: the old tuple got {outcome:?}"
                );
                assert!(!a.transport.has_route(&peer), "{how}: a route was installed");
                assert!(
                    !a.transport.has_proof_route(&peer),
                    "{how}: the refused tuple's lease lives"
                );
                if how == "replace" {
                    let successor = journal
                        .grant(&Hex([6_u8; 16]))
                        .expect("read")
                        .expect("grant")
                        .tuple();
                    assert_ne!(successor, tuple);
                    let outcome = owner
                        .handle(PeerOwnerRequest::FinishProof {
                            tuple: successor.clone(),
                        })
                        .await;
                    assert!(
                        matches!(&outcome, PeerOwnerOutcome::Handed { tuple: done } if **done == successor),
                        "{outcome:?}"
                    );
                    assert!(a.transport.has_route(&peer), "the successor's route");
                    // The old tuple is not what the owner holds.
                    assert!(matches!(
                        owner.handle(PeerOwnerRequest::Ready { tuple }).await,
                        PeerOwnerOutcome::Refused { .. }
                    ));
                }
            }
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R4: a client that goes away cancels its wait for a result, never the work the
    /// owner already accepted. The handoff finishes (the owner lock frees only when it
    /// has), and the lost acknowledgement is settled by asking about exactly this tuple.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_disconnect_cancels_the_wait_for_a_handoff_never_the_accepted_work() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let relay = "https://relay.example/";
            let a = host(1).await;
            let owner = Arc::new(a.owner(1));
            let (tuple, peer) = promoted_with_lease(&a, &owner, "agent-b", 2, relay).await;
            let pause = owner.hold_at("install-after-snapshot");
            let caller = {
                let (owner, tuple) = (Arc::clone(&owner), tuple.clone());
                tokio::spawn(
                    async move { owner.handle(PeerOwnerRequest::FinishProof { tuple }).await },
                )
            };
            pause.reached.notified().await;
            // The client is gone: its wait for the answer is dropped mid-request.
            caller.abort();
            assert!(caller.await.expect_err("aborted").is_cancelled());
            pause.resume.notify_one();
            // The accepted work completes: the owner lock is free only once it has.
            drop(owner.core.reconcile.lock().await);
            assert!(
                a.transport.has_route(&peer) && !a.transport.has_proof_route(&peer),
                "the disconnect left the handoff half done"
            );
            // The acknowledgement never reached the client; the owner knows what it holds.
            let held = owner
                .handle(PeerOwnerRequest::Ready {
                    tuple: tuple.clone(),
                })
                .await;
            assert!(
                matches!(&held, PeerOwnerOutcome::Handed { tuple: done } if **done == tuple),
                "{held:?}"
            );
            let other = AuthorityTuple {
                route_rev: "another-revision".to_owned(),
                ..tuple
            };
            assert!(matches!(
                owner.handle(PeerOwnerRequest::Ready { tuple: other }).await,
                PeerOwnerOutcome::Refused { .. }
            ));
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R5-262-04: `Ready` is one observation under the owner and roster locks: the exact
    /// tuple must be current in the files **and** installed. A revoke written after the
    /// install (the route still live) answers "not held", never "ready"; a busy control
    /// slot and an unreadable roster answer *unknown*, never "not installed".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ready_is_one_coherent_observation_and_unknown_is_not_not_installed() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let relay = "https://relay.example/";
            let a = host(1).await;
            let owner = a.owner(1);
            let (tuple, peer) = promoted_with_lease(&a, &owner, "agent-b", 2, relay).await;
            assert!(matches!(
                owner
                    .handle(PeerOwnerRequest::FinishProof {
                        tuple: tuple.clone()
                    })
                    .await,
                PeerOwnerOutcome::Handed { .. }
            ));
            let ready = |tuple: AuthorityTuple| PeerOwnerRequest::Ready { tuple };
            // Control: stable, current and installed.
            assert!(matches!(
                owner.handle(ready(tuple.clone())).await,
                PeerOwnerOutcome::Handed { .. }
            ));
            // A busy control slot is unknown.
            let slots = owner
                .core
                .control
                .acquire_many(u32::try_from(OWNER_CONTROL_SLOTS).expect("slots"))
                .await
                .expect("slots");
            assert!(
                matches!(
                    owner.handle(ready(tuple.clone())).await,
                    PeerOwnerOutcome::Unknown { .. }
                ),
                "a request that never ran was reported as an observation"
            );
            drop(slots);
            // An unreadable roster is unknown.
            let config = workspace_p2p_config_path(a.dir.path());
            // A pairing never writes the roster, so there may be none to keep.
            let kept = std::fs::read(&config).ok();
            std::fs::write(&config, b"{not json").expect("damage");
            let unreadable = owner.handle(ready(tuple.clone())).await;
            match kept {
                Some(kept) => std::fs::write(&config, kept).expect("repair"),
                None => std::fs::remove_file(&config).expect("repair"),
            }
            assert!(
                matches!(unreadable, PeerOwnerOutcome::Unknown { .. }),
                "{unreadable:?}"
            );
            // A revoke after the install: the route is still live, the tuple is not current.
            PairJournal::for_workspace(a.dir.path())
                .revoke("agent-b")
                .expect("revoke");
            assert!(a.transport.has_route(&peer), "premise: still installed");
            assert!(
                matches!(
                    owner.handle(ready(tuple)).await,
                    PeerOwnerOutcome::Refused { .. }
                ),
                "a revoked pairing was reported ready"
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R6-262-05: `Ready` judges "installed" **under** the roster lock it judged "current"
    /// under: while the observation is still being made, no writer can take the roster.
    /// Control: after the answer the lock is free again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ready_holds_the_roster_lock_until_it_has_judged_installation_too() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let a = host(1).await;
            let owner = Arc::new(a.owner(1));
            let (tuple, _peer) =
                promoted_with_lease(&a, &owner, "agent-b", 2, "https://relay.example/").await;
            assert!(matches!(
                owner
                    .handle(PeerOwnerRequest::FinishProof {
                        tuple: tuple.clone()
                    })
                    .await,
                PeerOwnerOutcome::Handed { .. }
            ));
            let pause = owner.hold_at("ready-before-release");
            let asking = {
                let owner = Arc::clone(&owner);
                tokio::spawn(async move { owner.handle(PeerOwnerRequest::Ready { tuple }).await })
            };
            pause.reached.notified().await;
            let config = a.config();
            let free = tokio::task::spawn_blocking(move || {
                matches!(
                    crate::adapters::peer_authority::raw::p2p_config::P2pConfigWriteLock::acquire_for_decision(
                        &config,
                        std::time::Duration::from_millis(200),
                    )
                    .expect("lock"),
                    crate::adapters::peer_authority::raw::p2p_config::DecisionLock::Held(_)
                )
            })
            .await
            .expect("join");
            assert!(
                !free,
                "the roster was free to a writer between `current` and `installed`"
            );
            pause.resume.notify_one();
            assert!(matches!(
                asking.await.expect("join"),
                PeerOwnerOutcome::Handed { .. }
            ));
            let config = a.config();
            assert!(
                matches!(
                    crate::adapters::peer_authority::raw::p2p_config::P2pConfigWriteLock::acquire_for_decision(
                        &config,
                        std::time::Duration::from_millis(200)
                    )
                    .expect("lock"),
                    crate::adapters::peer_authority::raw::p2p_config::DecisionLock::Held(_)
                ),
                "control: the roster is released once the observation ends"
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R6-262-05: an owner built over a transport that already holds a joined pairing's
    /// route (a restart over saved routes) restores that **exact tuple**: it answers
    /// `Ready` for it, and not for a tuple of another generation or route revision.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restarted_owner_answers_ready_for_the_exact_tuple_it_inherits() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let a = host(1).await;
            let first = a.owner(1);
            let (tuple, peer) =
                promoted_with_lease(&a, &first, "agent-b", 2, "https://relay.example/").await;
            assert!(matches!(
                first
                    .handle(PeerOwnerRequest::FinishProof {
                        tuple: tuple.clone()
                    })
                    .await,
                PeerOwnerOutcome::Handed { .. }
            ));
            assert!(a.transport.has_route(&peer), "premise: the route is held");
            // A second owner over the same transport and workspace: nothing installed it.
            let restarted = a.owner(1);
            let ready = |tuple: AuthorityTuple| PeerOwnerRequest::Ready { tuple };
            assert!(
                matches!(
                    restarted.handle(ready(tuple.clone())).await,
                    PeerOwnerOutcome::Handed { .. }
                ),
                "a held, current route was reported not installed after a restart"
            );
            let mut other = tuple.clone();
            other.route_rev = "another-revision".to_owned();
            assert!(
                matches!(
                    restarted.handle(ready(other)).await,
                    PeerOwnerOutcome::Refused { .. }
                ),
                "an inherited tuple answered for another revision"
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// A pending grant that is probe-only now, with its lease unstaged.
    fn proving_grant(
        a: &Host,
        ceremony: u8,
    ) -> (PairJournal, crate::domain::services::pairing::Grant, PeerId) {
        use crate::domain::services::pairing::Hex;
        let journal = PairJournal::for_workspace(a.dir.path());
        journal
            .begin_pending_routed(
                Hex([ceremony; 16]),
                "agent-b",
                Hex(signing(2).verifying_key().to_bytes()),
                Some("https://relay.example/".to_owned()),
            )
            .expect("pending");
        let grant = journal
            .begin_proving(&Hex([ceremony; 16]))
            .expect("proving")
            .expect("grant");
        (journal, grant, pin(2).peer_id().expect("peer id"))
    }

    /// R3-262-06 / R5: a proof request that waited for the owner lock past its grant's
    /// original deadline stages nothing, however the deadline was passed: the clock moved
    /// on, the host booted again, or the clock cannot be read at all. The grant is
    /// reloaded and the clock sampled **after** the wait.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_proof_request_that_waited_for_the_owner_lock_past_the_deadline_stages_nothing() {
        use crate::domain::services::pairing::PROVING_WINDOW_SECS;
        tokio::time::timeout(std::time::Duration::from_secs(180), async {
            for label in ["the clock passed it", "another boot", "no clock"] {
                let a = host(1).await;
                let owner = Arc::new(a.owner(1));
                let (journal, grant, peer) = proving_grant(&a, 4);
                let held = owner.core.reconcile.lock().await;
                let waiting = {
                    let (owner, tuple) = (Arc::clone(&owner), grant.tuple());
                    tokio::spawn(async move {
                        owner.handle(PeerOwnerRequest::PairProbe { tuple }).await
                    })
                };
                // Whatever the request already did, its deadline passes while it waits.
                match label {
                    "the clock passed it" => journal.advance_clock(PROVING_WINDOW_SECS + 1),
                    "another boot" => journal.simulate_reboot(),
                    _ => journal.make_clockless(),
                }
                drop(held);
                let outcome = waiting.await.expect("join");
                assert!(
                    matches!(&outcome, PeerOwnerOutcome::Refused { reason }
                        if reason.contains("No live pending pairing")),
                    "{label}: {outcome:?}"
                );
                assert!(
                    !a.transport.has_proof_route(&peer)
                        && a.transport.proof_lease_deadline(&peer).is_none(),
                    "{label}: a lease was staged for a grant whose window had passed"
                );
                assert!(!a.transport.relay_registered("https://relay.example/").await);
            }
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R5 control for the test above: with its window intact, the same request stages the
    /// grant's own deadline, untouched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_proof_request_inside_its_window_stages_the_grants_own_deadline() {
        tokio::time::timeout(std::time::Duration::from_secs(180), async {
            let a = host(1).await;
            let owner = Arc::new(a.owner(1));
            let (_journal, grant, peer) = proving_grant(&a, 4);
            let _ = owner
                .handle(PeerOwnerRequest::PairProbe {
                    tuple: grant.tuple(),
                })
                .await;
            assert_eq!(a.transport.proof_lease_deadline(&peer), grant.expires);
            assert_eq!(a.transport.proof_lease_tuple(&peer), Some(grant.tuple()));
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R5: an idle lease is retired at its **original** deadline with no later request,
    /// when the suspend-inclusive clock jumps (a suspend and resume, which no runtime timer
    /// counts); what an ordinary route of the same peer holds is untouched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_idle_lease_is_retired_at_its_original_deadline_after_a_jump_of_the_boot_clock() {
        use crate::domain::services::pairing::PROVING_WINDOW_SECS;
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let lease_relay = "https://relay.example/";
            let ordinary_relay = "https://ordinary.example/";
            let a = host(1).await;
            let owner = a.owner(1);
            let (journal, grant, peer) = proving_grant(&a, 4);
            let key = signing(2).verifying_key().to_bytes();
            a.transport
                .stage_route(
                    &peer,
                    &crate::adapters::iroh::relay_only_address(&key, ordinary_relay).expect("a"),
                )
                .await
                .expect("ordinary route");
            let (_, deadline) = owner
                .core
                .live_proof_grant(grant.ceremony)
                .await
                .expect("lease");
            a.transport
                .stage_proof_lease(
                    &grant.tuple(),
                    &peer,
                    &crate::adapters::iroh::relay_only_address(&key, lease_relay).expect("a"),
                    deadline,
                )
                .await
                .expect("lease");
            let ended = a.transport.proof_ended();
            assert!(a.transport.has_proof_route(&peer));
            journal.advance_clock(PROVING_WINDOW_SECS + 1);
            ended.notified().await;
            assert!(!a.transport.has_proof_route(&peer), "the lease lingers");
            assert!(
                !a.transport.relay_registered(lease_relay).await,
                "the expired lease's relay stayed on the endpoint"
            );
            assert!(
                a.transport.has_route(&peer) && a.transport.relay_registered(ordinary_relay).await,
                "the ordinary route lost what it holds"
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R4 / R5: a probe request dropped between the registry mutation and the endpoint
    /// work (its client went away) leaves a consistent lease: the accepted staging
    /// finishes, the relay is on the endpoint, and the lease still expires by itself.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_dropped_after_the_registry_mutation_leaves_a_lease_that_still_expires() {
        use crate::domain::services::pairing::PROVING_WINDOW_SECS;
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let relay = "https://relay.example/";
            let a = host(1).await;
            let owner = Arc::new(a.owner(1));
            let (journal, grant, peer) = proving_grant(&a, 4);
            let pause = a.transport.pause_at("after-lease-registered");
            let caller = {
                let (owner, tuple) = (Arc::clone(&owner), grant.tuple());
                tokio::spawn(
                    async move { owner.handle(PeerOwnerRequest::PairProbe { tuple }).await },
                )
            };
            pause.reached.notified().await;
            // The lease is in the registry; the endpoint work has not run. The client
            // goes away.
            caller.abort();
            assert!(caller.await.expect_err("aborted").is_cancelled());
            pause.resume.notify_one();
            drop(owner.core.reconcile.lock().await);
            assert!(a.transport.has_proof_route(&peer));
            assert!(
                a.transport.relay_registered(relay).await,
                "the accepted staging was cut short: its relay never reached the endpoint"
            );
            // And with nobody asking again, it expires by itself.
            let ended = a.transport.proof_ended();
            journal.advance_clock(PROVING_WINDOW_SECS + 1);
            ended.notified().await;
            assert!(!a.transport.has_proof_route(&peer));
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R5: expiry races the handoff, in both orders. If the handoff installs first, the
    /// lease is ended by it and the later expiry removes nothing; if the expiry wins, the
    /// handoff installs the committed route afresh. Either way the ordinary route is live,
    /// the lease is gone and the relay it names is on the endpoint.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn expiry_racing_a_handoff_never_removes_the_ordinary_route_in_either_order() {
        use crate::domain::services::pairing::PROVING_WINDOW_SECS;
        tokio::time::timeout(std::time::Duration::from_secs(180), async {
            let relay = "https://relay.example/";
            for expiry_first in [false, true] {
                let a = host(1).await;
                let owner = Arc::new(a.owner(1));
                let (tuple, peer) = promoted_with_lease(&a, &owner, "agent-b", 2, relay).await;
                let journal = PairJournal::for_workspace(a.dir.path());
                let ended = a.transport.proof_ended();
                if expiry_first {
                    journal.advance_clock(PROVING_WINDOW_SECS + 1);
                    ended.notified().await;
                    assert!(!a.transport.has_proof_route(&peer), "premise: expired");
                }
                let outcome = owner
                    .handle(PeerOwnerRequest::FinishProof {
                        tuple: tuple.clone(),
                    })
                    .await;
                assert!(
                    matches!(&outcome, PeerOwnerOutcome::Handed { tuple: done } if **done == tuple),
                    "expiry first {expiry_first}: {outcome:?}"
                );
                if !expiry_first {
                    // The deadline passes after the handoff ended the lease.
                    journal.advance_clock(PROVING_WINDOW_SECS + 1);
                }
                assert!(a.transport.has_route(&peer), "expiry first {expiry_first}");
                assert!(!a.transport.has_proof_route(&peer));
                assert!(
                    a.transport.relay_registered(relay).await,
                    "expiry first {expiry_first}: the ordinary route's relay is gone"
                );
            }
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R3-262-01: a handoff that cannot install the ordinary route (nothing promoted
    /// stands behind the alias) says so, installs nothing, and still ends the lease: a
    /// lease ends with its grant.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_handoff_without_a_promoted_pairing_installs_nothing_and_still_ends_the_lease() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            use crate::domain::services::pairing::Hex;
            let relay = "https://relay.example/";
            let a = host(1).await;
            let owner = a.owner(1);
            let journal = PairJournal::for_workspace(a.dir.path());
            let ceremony = Hex([6_u8; 16]);
            journal
                .begin_pending_routed(
                    ceremony,
                    "agent-b",
                    Hex(signing(2).verifying_key().to_bytes()),
                    Some(relay.to_owned()),
                )
                .expect("pending");
            let grant = journal
                .begin_proving(&ceremony)
                .expect("proving")
                .expect("grant");
            let peer = pin(2).peer_id().expect("peer id");
            let (_, deadline) = owner.core.live_proof_grant(ceremony).await.expect("lease");
            let address = crate::adapters::iroh::relay_only_address(
                &signing(2).verifying_key().to_bytes(),
                relay,
            )
            .expect("address");
            a.transport
                .stage_proof_lease(&grant.tuple(), &peer, &address, deadline)
                .await
                .expect("lease");
            // Never promoted.
            let outcome = owner
                .handle(PeerOwnerRequest::FinishProof {
                    tuple: grant.tuple(),
                })
                .await;
            match outcome {
                PeerOwnerOutcome::Refused { reason } => {
                    assert!(reason.contains("agent-b"), "{reason}");
                }
                other => panic!("a route nothing promoted was reported live: {other:?}"),
            }
            assert!(!a.transport.has_route(&peer), "an ordinary route appeared");
            assert!(
                !a.transport.has_proof_route(&peer),
                "the lease outlived its grant"
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R3-262-06: a lease lasts what its grant has left on the grant's own deadline.
    /// The owner's real probe request, asked again after most of the window has passed
    /// (an owner retry), never opens a fresh window: the lease's deadline is the grant's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_does_not_renew_the_lease_past_the_grants_own_deadline() {
        tokio::time::timeout(std::time::Duration::from_secs(180), async {
            use crate::domain::services::pairing::{Hex, PROVING_WINDOW_SECS};
            let relay = "https://relay.example/";
            let a = host(1).await;
            let owner = a.owner(1);
            let journal = PairJournal::for_workspace(a.dir.path());
            let ceremony = Hex([4_u8; 16]);
            let key = Hex(signing(2).verifying_key().to_bytes());
            journal
                .begin_pending_routed(ceremony, "agent-b", key, Some(relay.to_owned()))
                .expect("pending");
            let grant = journal
                .begin_proving(&ceremony)
                .expect("proving")
                .expect("grant");
            let peer = pin(2).peer_id().expect("peer id");
            let ask = || PeerOwnerRequest::PairProbe {
                tuple: grant.tuple(),
            };
            // The relay does not exist: each probe stages its lease and then cannot dial.
            let _ = owner.handle(ask()).await;
            let first = a.transport.proof_lease_deadline(&peer);
            assert_eq!(
                first, grant.expires,
                "the lease carries the grant's own deadline"
            );
            // Most of the window has passed when the owner retries (the lease is asked
            // for again, and the dial that follows takes a while).
            journal.advance_clock(PROVING_WINDOW_SECS - 60);
            let _ = owner.handle(ask()).await;
            let second = a.transport.proof_lease_deadline(&peer);
            assert_eq!(
                second, grant.expires,
                "a retry opened a fresh window instead of keeping the grant's original deadline"
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R3-262-04: a paired route an earlier build left behind, with no promoted grant
    /// behind it, is not reconciled into the running owner and is not "paired" for it:
    /// the staging request is refused, nothing is installed, the pin is untouched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_legacy_paired_route_is_not_staged_by_the_running_owner() {
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let relay = "https://relay.example/";
            let a = host(1).await;
            let b_id = pin(2).peer_id().expect("peer id");
            pin_peer_in_workspace_config(&a.config(), "agent-b", &pin(2)).expect("pin");
            let address = crate::adapters::iroh::relay_only_address(
                &signing(2).verifying_key().to_bytes(),
                relay,
            )
            .expect("address");
            crate::adapters::peer_authority::raw::p2p_reach::legacy_paired_entry(
                &crate::infrastructure::paths::workspace_p2p_reach_path(a.dir.path()),
                "agent-b",
                &address,
                1,
            );
            let owner = a.owner(1);
            for request in [
                PeerOwnerRequest::StageRoute {
                    alias: "agent-b".into(),
                },
                PeerOwnerRequest::FinishProof {
                    tuple: AuthorityTuple {
                        ceremony: crate::domain::services::pairing::Hex([9_u8; 16]),
                        generation: 0,
                        alias: "agent-b".into(),
                        peer: b_id.as_str().to_owned(),
                        relay: relay.to_owned(),
                        route_rev: "unknown".to_owned(),
                    },
                },
            ] {
                let outcome = owner.handle(request.clone()).await;
                assert!(
                    matches!(outcome, PeerOwnerOutcome::Refused { .. }),
                    "{request:?}: a legacy route was staged: {outcome:?}"
                );
            }
            assert!(!a.transport.has_route(&b_id), "the legacy route went live");
            assert_eq!(
                crate::adapters::peer_authority::raw::p2p_config::peer_dial_verdict_from_workspace(
                    a.dir.path(),
                    &b_id
                ),
                crate::domain::services::peer_dial::PeerDialVerdict::Admit,
                "the operator's pin is untouched"
            );
        })
        .await
        .expect("the test must finish in bounded time");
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
            crate::adapters::peer_authority::raw::p2p_config::remove_peer_from_workspace_config(
                &a.config(),
                "b",
            )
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
                .core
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
            crate::adapters::peer_authority::raw::p2p_config::remove_peer_from_workspace_config(
                &a.config(),
                "b",
            )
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
            crate::adapters::peer_authority::raw::p2p_reach::legacy_paired_entry(
                &crate::infrastructure::paths::workspace_p2p_reach_path(a.dir.path()),
                "b",
                &b.transport.local_address().expect("address"),
                1,
            );
            let owner = Arc::new(a.owner(1));
            // A reconciliation is in flight (the guard stands for one).
            let in_flight = owner.core.reconcile.lock().await;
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
            crate::adapters::peer_authority::raw::p2p_config::remove_peer_from_workspace_config(
                &a.config(),
                "b",
            )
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
            // A promoted pairing with b: its pin and the saved paired route its own
            // write carries (genuinely authorized: it joins in the journal's snapshot)...
            let journal = PairJournal::for_workspace(a.dir.path());
            let ceremony = crate::domain::services::pairing::Hex([3_u8; 16]);
            journal
                .begin_pending_routed(
                    ceremony,
                    "b",
                    crate::domain::services::pairing::Hex(signing(2).verifying_key().to_bytes()),
                    Some("https://relay.example/".to_owned()),
                )
                .expect("pending");
            journal.commit(&ceremony).expect("promoted");
            let reach_path = crate::infrastructure::paths::workspace_p2p_reach_path(a.dir.path());
            // ...which also names b's direct address, so the exchange takes the direct
            // path instead of the agreed relay (the authorized route stays exactly the
            // pairing's own write: same revision, same agreed relay).
            let direct = b.transport.local_address().expect("address");
            crate::adapters::peer_authority::raw::p2p_reach::edit_entry_keeping_revision(
                &reach_path,
                "b",
                |entry| {
                    let mut bundle: serde_json::Value =
                        serde_json::from_slice(entry.address.as_bytes()).expect("bundle");
                    let direct: serde_json::Value =
                        serde_json::from_slice(direct.as_bytes()).expect("direct");
                    for addr in direct["addrs"].as_array().expect("addrs") {
                        bundle["addrs"]
                            .as_array_mut()
                            .expect("addrs")
                            .push(addr.clone());
                    }
                    entry.address =
                        PeerAddress::from_bytes(serde_json::to_vec(&bundle).expect("json"))
                            .expect("address");
                },
            );
            assert!(
                journal.is_paired("b"),
                "premise: an authorized pairing route"
            );
            let (text, failed) = rendered(
                a.owner(1)
                    .handle(PeerOwnerRequest::Probe { alias: "b".into() })
                    .await,
            );
            assert!(failed, "{text}");
            assert!(!text.contains("is reachable:"), "{text}");
            assert!(text.contains("not through the relay agreed"), "{text}");
            // The route another writer overwrote it with (same key, direct, marked paired,
            // a revision of its own) is not the pairing's and does not qualify as one.
            crate::adapters::peer_authority::raw::p2p_reach::legacy_paired_entry(
                &reach_path,
                "b",
                &direct,
                2,
            );
            assert!(
                !journal.is_paired("b")
                    && crate::adapters::peer_authority::raw::p2p_reach::owner_routing(
                        a.dir.path(),
                        "b"
                    ) == crate::adapters::peer_authority::OwnerRouting::Ordinary,
                "an overwritten route kept the pairing's standing"
            );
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

    /// Give the saved route of `alias` a direct address of `target` as well, without
    /// changing its revision: the route stays exactly the pairing's own write, and an
    /// exchange can reach the peer without a relay that does not exist.
    fn add_direct_address(reach_path: &std::path::Path, alias: &str, target: &IrohPeerTransport) {
        let direct = target.local_address().expect("address");
        crate::adapters::peer_authority::raw::p2p_reach::edit_entry_keeping_revision(
            reach_path,
            alias,
            |entry| {
                let mut bundle: serde_json::Value =
                    serde_json::from_slice(entry.address.as_bytes()).expect("bundle");
                let direct: serde_json::Value =
                    serde_json::from_slice(direct.as_bytes()).expect("direct");
                for addr in direct["addrs"].as_array().expect("addrs") {
                    bundle["addrs"]
                        .as_array_mut()
                        .expect("addrs")
                        .push(addr.clone());
                }
                entry.address = PeerAddress::from_bytes(serde_json::to_vec(&bundle).expect("json"))
                    .expect("address");
            },
        );
    }

    /// Run `request` on `owner` for at most `limit`: a ping to a host that has no ingress
    /// waits a long time for its verdict, and what is asked here is only which route it
    /// used.
    async fn run_for(
        owner: &TransportOwner,
        request: PeerOwnerRequest,
        limit: std::time::Duration,
    ) {
        let _ = tokio::time::timeout(limit, owner.handle(request)).await;
    }

    /// R5-262-02 / R8, items 3 and 4: a pairing is replaced by the **same key through a
    /// different relay**, durably, and the successor's live handoff fails or never comes.
    /// The warm predecessor route and its relay stay on the transport, and neither may be
    /// used or credited: the relay carries no ordinary arrival, the route names no relay to
    /// credit, a handoff for the replaced tuple is refused, and a normal owner probe stages
    /// the **successor's** route (never reusing the cached predecessor). The exact handoff
    /// then succeeds, and an independent operator route survives the whole time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_successor_revision_retires_the_predecessors_live_route_and_relay_when_its_handoff_fails()
     {
        tokio::time::timeout(std::time::Duration::from_secs(240), async {
            use crate::domain::services::pairing::{GrantState, Hex};
            let (relay_one, relay_two) =
                ("https://relay-one.example/", "https://relay-two.example/");
            let (a, b, c) = (host(1).await, host(2).await, host(3).await);
            for host in [&b, &c] {
                pin_peer_in_workspace_config(&host.config(), "a", &pin(1)).expect("pins a");
                host.transport
                    .set_probe_gate(Arc::new(WorkspaceProbeGate::new(
                        host.dir.path().to_path_buf(),
                    )));
            }
            // The independent operator route: an ordinary pin and route to c.
            let c_id = pin(3).peer_id().expect("peer id");
            pin_peer_in_workspace_config(&a.config(), "c", &pin(3)).expect("a pins c");
            peer_authority::record_route(
                &workspace_p2p_reach_path(a.dir.path()),
                &a.config(),
                "c",
                &c_id,
                &c.transport.local_address().expect("address"),
                1,
            )
            .expect("c's route");
            let owner = a.owner(1);
            let reach_path = workspace_p2p_reach_path(a.dir.path());

            // The predecessor: promoted, handed off, warmed by a normal probe and ping.
            let (first, peer) = promoted_with_lease(&a, &owner, "b", 2, relay_one).await;
            add_direct_address(&reach_path, "b", &b.transport);
            let handed = owner
                .handle(PeerOwnerRequest::FinishProof {
                    tuple: first.clone(),
                })
                .await;
            assert!(
                matches!(handed, PeerOwnerOutcome::Handed { .. }),
                "{handed:?}"
            );
            let probe = |alias: &str| PeerOwnerRequest::Probe {
                alias: alias.to_owned(),
            };
            let (text, _) = rendered(owner.handle(probe("b")).await);
            assert!(text.contains("b"), "{text}");
            run_for(
                &owner,
                PeerOwnerRequest::Ping {
                    alias: "b".into(),
                    count: 1,
                    interval_ms: 0,
                },
                std::time::Duration::from_secs(4),
            )
            .await;
            let (text, failed) = rendered(owner.handle(probe("c")).await);
            assert!(!failed, "control: the independent route is usable: {text}");
            assert_eq!(
                a.transport.route_rev(&peer).as_deref(),
                Some(first.route_rev.as_str()),
                "premise: the predecessor's route is live and warm"
            );
            assert!(a.transport.relay_permits(&peer, relay_one));
            assert_eq!(a.transport.route_relays(&peer), [relay_one]);

            // Same key, different relay, durably.
            let journal = PairJournal::for_workspace(a.dir.path());
            let second_id = Hex([6_u8; 16]);
            journal
                .begin_pending_routed(
                    second_id,
                    "b",
                    Hex(signing(2).verifying_key().to_bytes()),
                    Some(relay_two.to_owned()),
                )
                .expect("pending");
            assert_eq!(
                journal.commit(&second_id).expect("replaced"),
                GrantState::Committed
            );
            let second = journal
                .grant(&second_id)
                .expect("read")
                .expect("grant")
                .tuple();
            assert_ne!(first.route_rev, second.route_rev);
            add_direct_address(&reach_path, "b", &b.transport);

            // The successor's live handoff has not happened: the predecessor's route is
            // still on the transport and is neither usable nor credited.
            assert_eq!(
                a.transport.route_rev(&peer).as_deref(),
                Some(first.route_rev.as_str()),
                "premise: the cached predecessor route is still live"
            );
            assert!(
                !a.transport.relay_permits(&peer, relay_one),
                "the predecessor's relay still carries traffic for the replaced pairing"
            );
            assert!(
                !a.transport.relayed_arrival_is_ordinary(&peer, relay_one),
                "an ordinary frame was admitted on the predecessor's relay"
            );
            assert!(
                a.transport.route_relays(&peer).is_empty(),
                "the predecessor's route earns relay credit"
            );
            // A failed handoff: the replaced tuple is refused and changes nothing.
            let refused = owner
                .handle(PeerOwnerRequest::FinishProof {
                    tuple: first.clone(),
                })
                .await;
            assert!(
                matches!(refused, PeerOwnerOutcome::Refused { .. }),
                "{refused:?}"
            );
            assert!(!a.transport.relay_permits(&peer, relay_one));
            assert!(a.transport.route_relays(&peer).is_empty());

            // A normal owner probe reuses nothing of the predecessor: it stages the route
            // of the revision that is current, and says nothing of the old relay.
            let (text, _) = rendered(owner.handle(probe("b")).await);
            assert!(!text.contains(relay_one), "{text}");
            assert_eq!(
                a.transport.route_rev(&peer).as_deref(),
                Some(second.route_rev.as_str()),
                "a normal probe reused the predecessor's cached route"
            );
            assert_eq!(a.transport.route_relays(&peer), [relay_two]);
            assert!(!a.transport.relay_permits(&peer, relay_one));
            assert!(a.transport.relay_permits(&peer, relay_two));

            // The exact handoff of the current tuple is acknowledged; the independent
            // operator route was never disturbed.
            let handed = owner
                .handle(PeerOwnerRequest::FinishProof {
                    tuple: second.clone(),
                })
                .await;
            assert!(
                matches!(&handed, PeerOwnerOutcome::Handed { tuple } if **tuple == second),
                "{handed:?}"
            );
            let (text, failed) = rendered(owner.handle(probe("c")).await);
            assert!(!failed, "the independent route did not survive: {text}");
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R5-262-02 for an ordinary route: the same key and **equal bytes**, rewritten, is a
    /// different write. The next normal probe and ping stage the new write; neither reuses
    /// the cached one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rewritten_ordinary_route_is_restaged_by_the_next_probe_and_ping() {
        tokio::time::timeout(std::time::Duration::from_secs(240), async {
            let (a, b) = (host(1).await, host(2).await);
            pin_peer_in_workspace_config(&b.config(), "a", &pin(1)).expect("b pins a");
            b.transport.set_probe_gate(Arc::new(WorkspaceProbeGate::new(
                b.dir.path().to_path_buf(),
            )));
            pin_peer_in_workspace_config(&a.config(), "b", &pin(2)).expect("a pins b");
            let b_id = pin(2).peer_id().expect("peer id");
            let reach_path = workspace_p2p_reach_path(a.dir.path());
            let address = b.transport.local_address().expect("address");
            let record = || {
                peer_authority::record_route(&reach_path, &a.config(), "b", &b_id, &address, 1)
                    .expect("route");
                match peer_authority::saved_routes_at(&reach_path) {
                    crate::domain::models::PeerReachState::Present(store) => {
                        store.peer("b").expect("entry").rev.clone()
                    }
                    other => panic!("{other:?}"),
                }
            };
            let owner = a.owner(1);
            let probe = || PeerOwnerRequest::Probe {
                alias: "b".to_owned(),
            };
            let first = record();
            let (text, failed) = rendered(owner.handle(probe()).await);
            assert!(!failed, "{text}");
            assert_eq!(
                a.transport.route_rev(&b_id).as_deref(),
                Some(first.as_str())
            );
            // Equal bytes, written again: a new revision.
            let second = record();
            assert_ne!(first, second, "premise: the rewrite is a new write");
            let (text, failed) = rendered(owner.handle(probe()).await);
            assert!(!failed, "{text}");
            assert_eq!(
                a.transport.route_rev(&b_id).as_deref(),
                Some(second.as_str()),
                "a normal probe reused the cached route of an earlier write"
            );
            // And again for a ping.
            let third = record();
            run_for(
                &owner,
                PeerOwnerRequest::Ping {
                    alias: "b".into(),
                    count: 1,
                    interval_ms: 0,
                },
                std::time::Duration::from_secs(4),
            )
            .await;
            assert_eq!(
                a.transport.route_rev(&b_id).as_deref(),
                Some(third.as_str()),
                "a normal ping reused the cached route of an earlier write"
            );
        })
        .await
        .expect("the test must finish in bounded time");
    }

    /// R7-262-03 through the real owner handler: an ordinary probe pauses after its stream
    /// is open and before it writes. A revoke or a same-key route replacement that completes
    /// in that gap means no challenge is written and nothing is credited; the control
    /// (nothing changed) probes and is credited.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ordinary_probe_writes_nothing_for_a_route_retired_while_its_stream_opened() {
        struct CountingGate(Arc<std::sync::atomic::AtomicUsize>);
        #[async_trait::async_trait]
        impl crate::adapters::iroh::ProbeGate for CountingGate {
            async fn admit(&self, _peer: &PeerId) -> crate::adapters::iroh::ProbeAdmission {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::adapters::iroh::ProbeAdmission::Admit
            }
        }
        tokio::time::timeout(std::time::Duration::from_secs(240), async {
            for change in ["none", "revoke", "replace", "replace-after-answer"] {
                let (a, b) = (host(1).await, host(2).await);
                let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                b.transport
                    .set_probe_gate(Arc::new(CountingGate(Arc::clone(&asked))));
                pin_peer_in_workspace_config(&a.config(), "b", &pin(2)).expect("a pins b");
                let b_id = pin(2).peer_id().expect("peer id");
                let reach_path = workspace_p2p_reach_path(a.dir.path());
                let address = b.transport.local_address().expect("address");
                peer_authority::record_route(&reach_path, &a.config(), "b", &b_id, &address, 1)
                    .expect("route");
                let owner = Arc::new(a.owner(1));
                let pause = a.transport.pause_at("probe-before-write");
                let credit = a.transport.pause_at("probe-before-credit");
                let probing = {
                    let owner = Arc::clone(&owner);
                    tokio::spawn(async move {
                        owner
                            .handle(PeerOwnerRequest::Probe { alias: "b".into() })
                            .await
                    })
                };
                pause.reached.notified().await;
                match change {
                    "revoke" => {
                        crate::adapters::peer_authority::raw::p2p_config::remove_peer_from_workspace_config(
                            &a.config(),
                            "b",
                        )
                        .expect("revoke");
                    }
                    "replace" | "replace-after-answer" => {
                        if change == "replace-after-answer" {
                            // The challenge is written and answered under the current
                            // route; the replacement lands before the answer is credited.
                            pause.resume.notify_one();
                            credit.reached.notified().await;
                        }
                        peer_authority::record_route(
                            &reach_path,
                            &a.config(),
                            "b",
                            &b_id,
                            &address,
                            2,
                        )
                        .expect("replacement route");
                    }
                    _ => {}
                }
                if change == "replace-after-answer" {
                    credit.resume.notify_one();
                } else {
                    pause.resume.notify_one();
                    credit.resume.notify_one();
                }
                let (text, failed) = rendered(probing.await.expect("join"));
                let asked = asked.load(std::sync::atomic::Ordering::SeqCst);
                if change == "none" {
                    assert!(!failed && asked >= 1, "control: {text} (asked {asked})");
                } else if change == "replace-after-answer" {
                    assert!(
                        failed && asked >= 1,
                        "the answer was credited to a retired route: {text} (asked {asked})"
                    );
                } else {
                    assert!(failed, "{change}: a retired route was credited: {text}");
                    assert_eq!(asked, 0, "{change}: a challenge was written");
                }
            }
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

    // ── R7 (W7): relay credit is an observation, never whole-exchange proof ────────────

    #[cfg(feature = "p2p")]
    fn observed(
        rtt_ms: u64,
        path: crate::domain::models::PathObservation,
        stable: bool,
    ) -> crate::adapters::iroh::ProbeOutcome {
        crate::adapters::iroh::ProbeOutcome {
            rtt: std::time::Duration::from_millis(rtt_ms),
            path,
            path_stable: stable,
        }
    }

    /// A relay and round trip are credited only for a stable observation, for a paired
    /// and an unpaired peer alike; a paired peer is credited only its agreed relay.
    #[cfg(feature = "p2p")]
    #[test]
    fn a_relay_is_credited_only_for_a_stable_observation_of_the_agreed_relay() {
        use crate::adapters::cli::peer::probe::ProbeReport;
        use crate::domain::models::PathObservation::{Direct, Other, Relayed};
        let agreed = vec!["https://agreed.example/".to_owned()];
        let relay = |host: &str| Relayed {
            host: host.to_owned(),
        };
        // Paired, stable, agreed relay: credited (the positive control).
        assert_eq!(
            probe_reach_report(
                true,
                &agreed,
                &observed(9, relay("https://agreed.example/"), true)
            ),
            ProbeReport::Reached {
                rtt_ms: 9,
                path: relay("https://agreed.example/")
            }
        );
        // Paired, unstable: no credit, whatever the later observation was.
        for path in [relay("https://agreed.example/"), Direct, Other] {
            assert!(
                matches!(
                    probe_reach_report(true, &agreed, &observed(9, path, false)),
                    ProbeReport::PathUnknown { .. }
                ),
                "an unstable observation credited a paired peer"
            );
        }
        // Paired, stable, but not the agreed relay (another relay, direct, unknown).
        for path in [relay("https://elsewhere.example/"), Direct, Other] {
            assert!(
                matches!(
                    probe_reach_report(true, &agreed, &observed(9, path, true)),
                    ProbeReport::OffRoute { .. }
                ),
                "a path that is not the agreed relay was credited"
            );
        }
        // Unpaired: a stable observation is reported; an unstable one withholds the path.
        assert_eq!(
            probe_reach_report(
                false,
                &[],
                &observed(4, relay("https://any.example/"), true)
            ),
            ProbeReport::Reached {
                rtt_ms: 4,
                path: relay("https://any.example/")
            }
        );
        let unstable = probe_reach_report(
            false,
            &[],
            &observed(4, relay("https://any.example/"), false),
        );
        assert_eq!(unstable, ProbeReport::ReachedPathUnstable { rtt_ms: 4 });
        let text = crate::adapters::cli::peer::probe::probe_text("hq", &unstable);
        assert!(!text.contains("any.example"), "no relay is named: {text}");
        assert!(!unstable.failed(), "the peer did answer");
    }

    /// The words say **observed** and never claim the whole exchange's bytes took a path.
    #[cfg(feature = "p2p")]
    #[test]
    fn a_probe_reports_the_path_as_observed_not_as_carried() {
        use crate::adapters::cli::peer::probe::probe_text;
        use crate::domain::models::PathObservation::{Direct, Other, Relayed};
        let agreed = vec!["https://agreed.example/".to_owned()];
        for (paired, path) in [
            (
                true,
                Relayed {
                    host: "https://agreed.example/".to_owned(),
                },
            ),
            (false, Direct),
            (false, Other),
            (true, Direct),
        ] {
            let report = probe_reach_report(paired, &agreed, &observed(3, path, true));
            let text = probe_text("hq", &report);
            assert!(text.contains("observed"), "{text}");
            assert!(!text.contains("Carried"), "whole-exchange wording: {text}");
        }
        let relayed = probe_text(
            "hq",
            &probe_reach_report(
                true,
                &agreed,
                &observed(
                    3,
                    Relayed {
                        host: "https://agreed.example/".to_owned(),
                    },
                    true,
                ),
            ),
        );
        assert!(relayed.contains("not proof that every byte"), "{relayed}");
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
        use crate::adapters::peer_authority::raw::p2p_config::remove_peer_from_workspace_config;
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
                    grant: crate::domain::models::conversation_delivery::GrantId::parse("g1")
                        .unwrap(),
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
            async fn peer_revoked(&self, peer: &PeerId) {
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
                        grant: crate::domain::models::conversation_delivery::GrantId::parse("g1")
                            .unwrap(),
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
                decision_pending: false,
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
            let result = run_cli_send(dir.path(), arguments, &mut out).await;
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
            run_cli_send(dir.path(), args("hello", None, None), &mut out)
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

/// The relay a promoted pairing agreed, as the room link hands it to the transport.
#[cfg(all(test, unix, feature = "p2p"))]
mod room_route_tests {
    use super::*;
    use crate::adapters::relay_config::{load_workspace_relay_config, relay_url_set};
    use crate::adapters::shared_room::PairedRoutes as _;
    use crate::domain::services::pairing::Hex;
    use crate::domain::services::peer_reach_filter::canonical_relay_url;

    const RELAY: &str = "https://relay.example/";

    fn public(seed: u8) -> [u8; 32] {
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
            .verifying_key()
            .to_bytes()
    }

    fn peer(seed: u8) -> PeerId {
        PeerId::from_public_key(&public(seed)).expect("a peer id")
    }

    fn workspace_with_relay(relays: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("workspace");
        let path = crate::infrastructure::paths::workspace_relay_config_path(dir.path());
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(
            &path,
            serde_json::json!({ "mode": "configured", "relays": relays }).to_string(),
        )
        .expect("relay.json");
        dir
    }

    fn pair(workspace: &std::path::Path, seed: u8, relay: &str) {
        let journal = Pairings::for_workspace(workspace);
        let ceremony = Hex([1; 16]);
        journal
            .begin_pending_routed(ceremony, "srv", Hex(public(seed)), Some(relay.to_owned()))
            .expect("pending");
        journal.commit(&ceremony).expect("commit");
    }

    /// The string the pairing gives is the string the relay set and the transport's
    /// `allows` compare: the canonical form, in the operator's set.
    #[test]
    fn the_paired_relay_is_written_as_the_relay_set_names_it() {
        let dir = workspace_with_relay(&[RELAY]);
        pair(dir.path(), 7, RELAY);
        let routes = WorkspacePairedRoutes::new(dir.path().to_path_buf());

        let relay = routes.paired_relay(&peer(7)).expect("a pairing relay");

        let mode = load_workspace_relay_config(
            &crate::infrastructure::paths::workspace_relay_config_path(dir.path()),
        )
        .mode();
        assert!(relay_url_set(&mode).contains(&relay), "{relay}");
        assert_eq!(canonical_relay_url(&relay).as_deref(), Some(relay.as_str()));
        assert_eq!(relay, RELAY);
    }

    #[test]
    fn only_a_promoted_pairing_names_a_relay() {
        let dir = workspace_with_relay(&[RELAY]);
        pair(dir.path(), 7, RELAY);
        let routes = WorkspacePairedRoutes::new(dir.path().to_path_buf());

        assert!(routes.paired_relay(&peer(8)).is_none(), "a stranger");
        let other = tempfile::tempdir().expect("workspace");
        let none = WorkspacePairedRoutes::new(other.path().to_path_buf());
        assert!(none.paired_relay(&peer(7)).is_none(), "no pairing here");
    }

    /// A promoted pairing's relay is the pairing's own exception to the operator's set: the
    /// dial map keeps it for that peer (26.2), so it is given here. A room frame cannot use
    /// it to open a connection the ordinary route could not: `send_room_frame` asks the
    /// transport's `allows`, which passes only an operator relay or the relay the owner staged
    /// for this peer at its current pairing revision (the room_boundary case
    /// `production_send` pins the refusal at the dial).
    #[test]
    fn a_pairing_relay_outside_the_configured_set_is_the_pairings_own_exception() {
        let dir = workspace_with_relay(&["https://configured.example/"]);
        pair(dir.path(), 7, RELAY);
        let routes = WorkspacePairedRoutes::new(dir.path().to_path_buf());
        assert_eq!(routes.paired_relay(&peer(7)).as_deref(), Some(RELAY));
    }
}
