// The typed handle of the pairing ceremony's transactions is importable...
use rustain::adapters::peer_authority::Pairings;

pub fn main() {
    let _ = std::any::type_name::<Pairings>();
}
