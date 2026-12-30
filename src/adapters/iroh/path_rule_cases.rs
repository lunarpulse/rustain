//! The rule that turns a connection's open paths into a [`PathObservation`].

use super::{PathKind, judge_paths, only_ip};
use crate::domain::models::PathObservation;

fn relay() -> PathKind {
    PathKind::Relay("https://relay.example/".to_owned())
}

fn relayed() -> PathObservation {
    PathObservation::Relayed {
        host: "https://relay.example/".to_owned(),
    }
}

#[test]
fn the_selected_path_decides_whatever_else_is_open() {
    use PathKind::{Ip, Other};
    let cases = [
        (Ip, vec![Ip], PathObservation::Direct),
        (Ip, vec![Ip, relay()], PathObservation::Direct),
        (relay(), vec![relay()], relayed()),
        (relay(), vec![Ip, relay()], relayed()),
        (Other, vec![Other], PathObservation::Other),
        (Other, vec![Ip, Other], PathObservation::Other),
    ];
    for (selected, open, want) in cases {
        assert_eq!(
            judge_paths(Some(&selected), &open),
            want,
            "selected {selected:?} among {open:?}"
        );
    }
}

#[test]
fn with_nothing_selected_only_an_all_ip_set_is_direct() {
    use PathKind::{Ip, Other};
    let cases = [
        (vec![Ip], PathObservation::Direct),
        (vec![Ip, Ip], PathObservation::Direct),
        (vec![Ip, relay()], PathObservation::Other),
        (vec![relay()], PathObservation::Other),
        (vec![Other], PathObservation::Other),
        (vec![Ip, Other], PathObservation::Other),
        (vec![], PathObservation::Other),
    ];
    for (open, want) in cases {
        assert_eq!(judge_paths(None, &open), want, "open {open:?}");
    }
}

#[test]
fn a_set_is_ip_only_when_it_has_paths_and_all_are_ip() {
    use PathKind::Ip;
    assert!(only_ip(&[Ip]));
    assert!(only_ip(&[Ip, Ip]));
    assert!(!only_ip(&[]));
    assert!(!only_ip(&[Ip, relay()]));
    assert!(!only_ip(&[PathKind::Other]));
}
