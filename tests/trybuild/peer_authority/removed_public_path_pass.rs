// The path the storage's types are exposed under now.
use rustain::adapters::peer_authority::PairJournal;

fn main() {
    let _ = std::any::type_name::<PairJournal>();
}
