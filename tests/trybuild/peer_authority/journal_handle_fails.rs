// ...the journal behind it is not: no import of the private journal type resolves.
use rustain::adapters::peer_authority::PairJournal;

fn main() {
    let _ = std::any::type_name::<PairJournal>();
}
