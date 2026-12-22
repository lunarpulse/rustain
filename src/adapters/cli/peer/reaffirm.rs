//! `rustain peer reaffirm <alias>` — claim a pin as your own (Story 26.2, R8b).
//!
//! A roster pin carries no record of who put it there. Pins `peer add` writes, pins that
//! were on the roster before pairing existed, and pins you reaffirm here are **yours**: a
//! pairing's revoke or cancellation never removes them. A pin that was typed into
//! `p2p.json` by hand, or written by an older `peer add`, after provenance began being
//! recorded has no owner on record, so it cannot be told from a pairing's pin whose
//! revoke is still owed: it is not admitted until you confirm it here.
//!
//! # The confirm is the gate, and it has no bypass
//!
//! `reaffirm` shows the fingerprint **already pinned** and records ownership only on an
//! explicit `y`, exactly like `peer add`: no `--yes`, no `--force`, and without a terminal
//! it refuses with a named reason and writes nothing. It takes no ticket and reads no
//! address: the key being confirmed is the one on the roster, revalidated under the roster
//! lock, so a key that changed since the card was shown is refused rather than adopted.

use crate::adapters::cli::peer::rows::sanitize_for_terminal;
use crate::domain::models::PeerId;

/// The named reason a non-interactive `peer reaffirm` gives.
pub const NO_TERMINAL_REFUSAL: &str = concat!(
    "Refusing to reaffirm without a confirm: `peer reaffirm` needs an interactive terminal ",
    "so you can compare the fingerprint out of band, and there is no flag that skips that ",
    "step. Nothing was written. Run it from a terminal."
);

/// Copy for a cancelled confirm.
pub const DECLINED: &str =
    "Cancelled at the confirm. Nothing was written; the pin's ownership is unchanged.";

/// Copy for an alias that pins no key.
#[must_use]
pub fn not_pinned_text(alias: &str) -> String {
    format!(
        "No pinned key is recorded under {:?}; nothing to reaffirm. `rustain peer list` shows \
         what is configured. A key you have not pinned is imported with `rustain peer add`.",
        sanitize_for_terminal(alias)
    )
}

/// Copy for a roster, ledger or provenance record that could not be read.
#[must_use]
pub fn unreadable_text(reason: &str) -> String {
    format!(
        "Refusing to reaffirm: the state this needs could not be read ({}). Nothing was \
         written — fix or restore it first.",
        sanitize_for_terminal(reason)
    )
}

/// Copy for a pin that is no longer the one that was confirmed.
#[must_use]
pub fn changed_text(alias: &str, why: &str) -> String {
    format!(
        "Refusing to reaffirm {}: {}. The key you confirmed is not the one pinned now, and a \
         changed key is never treated as confirmed. Nothing was written; run `rustain peer \
         show {}` and reaffirm again if the new key is the one you mean.",
        sanitize_for_terminal(alias),
        sanitize_for_terminal(why),
        sanitize_for_terminal(alias)
    )
}

/// The line printed after ownership was recorded.
#[must_use]
pub fn recorded_text(alias: &str, peer_id: &PeerId, restored: bool) -> String {
    let alias = sanitize_for_terminal(alias);
    let short = crate::domain::models::peer_fingerprint(peer_id);
    let restored = if restored {
        "\nAn owed revoke of an earlier pairing was settled and removed that pin; the key you \
         confirmed was pinned again."
    } else {
        ""
    };
    format!(
        "Reaffirmed {alias} ({short}): this pin is now recorded as yours, independent of any \
         pairing.{restored}\nIt admits the peer on its next frame."
    )
}
