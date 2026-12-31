// The path the typed pairing handle is exposed under now.
use rustain::adapters::peer_authority::Pairings;

pub fn main() {
    let _ = std::any::type_name::<Pairings>();
}
