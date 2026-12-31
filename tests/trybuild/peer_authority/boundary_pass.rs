// The twin of the compile-fail cases: the boundary the authority module does expose.
use rustain::adapters::peer_authority;

pub fn main() {
    let _decide = peer_authority::admission;
    let _ceremonies = std::any::type_name::<peer_authority::Pairings>();
}
