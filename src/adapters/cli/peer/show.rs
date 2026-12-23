//! `rustain peer show <alias>` — both keys whole (Story 18.4b, AC5).
//!
//! AC4 sends the operator here to compare a mismatch, so nothing on this surface
//! is truncated. Read-only, over the effective list: an alias a pairing owns shows its key
//! and says so.

use std::io::Write;

use anyhow::Result;

use crate::adapters::cli::peer::rows::{render_roster, sanitize_for_terminal, show_text};
use crate::adapters::peer_authority::EffectivePeers;

/// Render one entry, or say which of the four list states prevented it.
pub fn render_peer_show(
    alias: &str,
    peers: &EffectivePeers,
    relay: &crate::domain::models::RelayConfigState,
    out: &mut impl Write,
) -> Result<()> {
    let rows = match peers {
        EffectivePeers::Populated(rows) => rows,
        other => {
            // Reuse the four-state copy rather than inventing a second wording
            // for "there is nothing to show".
            write!(
                out,
                "{}",
                render_roster(&other.clone().into_roster(), None, relay)
            )?;
            return Ok(());
        }
    };
    let named: Vec<_> = rows.iter().filter(|row| row.alias == alias).collect();
    if named.is_empty() {
        writeln!(
            out,
            "No entry named {:?} in the effective peer list. `rustain peer list` shows what is\nconfigured.",
            sanitize_for_terminal(alias)
        )?;
        // Naming the four states here too keeps a populated-but-missing
        // alias distinct from an absent or unreadable list.
        writeln!(out, "{} configured.", rows.len())?;
        return Ok(());
    }
    for row in named {
        write!(
            out,
            "{}",
            show_text(&row.alias, row.key.as_ref(), row.peer_id.as_ref(), relay)
        )?;
        writeln!(out, "source: {}", row.source.label())?;
        if let Some(why) = &row.unresolved {
            writeln!(out, "unresolved: {}", sanitize_for_terminal(why))?;
        }
    }
    Ok(())
}
