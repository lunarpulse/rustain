// The same rename, of the module the authority exposes.
use rustain::adapters::peer_authority as authority;

pub fn main() {
    let _ = std::any::type_name::<authority::Pairings>();
}
