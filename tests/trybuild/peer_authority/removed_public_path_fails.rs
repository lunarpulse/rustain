// The storage's former public path no longer exists.
use rustain::adapters::pair_journal::PairJournal;

fn main() {
    let _ = std::any::type_name::<PairJournal>();
}
