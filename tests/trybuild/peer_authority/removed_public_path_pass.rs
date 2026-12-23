// The path the typed pairing handle is exposed under now.
use rustain::adapters::peer_authority::Pairings;

fn main() {
    let _ = std::any::type_name::<Pairings>();
}
