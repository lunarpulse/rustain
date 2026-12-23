// The same module, renamed on import.
use rustain::adapters::peer_authority::pair_journal as journal;

fn main() {
    let _ = std::any::type_name::<journal::PairJournal>();
}
