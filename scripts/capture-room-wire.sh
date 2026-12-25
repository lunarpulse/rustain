#!/usr/bin/env bash
# Capture the room wire and the room objects of the protocol versions into
# tests/fixtures/room_wire/ (v1/, talk-v2/) (Story 28.1, Task 0b, RR-281-9; Story 28.2).
#
# A capture is a deliberate act and writes only where this script says. Nothing in a fixture
# depends on the host, the time or the revision, so a second capture is byte-identical
# (`--verify` proves it).
#
#   version 1  one room of several hosts over real iroh QUIC from fixed seeds and a fixed
#              clock: genesis, entries, projection, frames and refusals (the ignored test
#              `room_boundary::room_wire::capture_room_wire`, guarded by `room_wire_fixtures_hold`)
#   version 2  (talk-v2/, not v2/: the guard of `v<N>/` expects the six files of a captured
#              scene over QUIC, which this version has not got) the bytes of the five entries a room of version 2 adds and of the named model
#              block (the tests `room_wire_capture_*`, which fail when a fixture differs)
#
# usage: scripts/capture-room-wire.sh [--version N] [--out DIR] [--verify]
#
#   --version N   capture only version N (default: every version)
#   --out DIR     where to write (default the version's own directory); one version only
#   --verify      capture twice into temporary directories and fail unless both are identical
#                 to each other and to the directories the fixtures live in; writes nothing there
#
# Run one cargo at a time. CARGO_TARGET_DIR is taken from the environment.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
versions="1 2"
out=""
verify=0
while [ $# -gt 0 ]; do
    case "$1" in
        --version) versions="$2"; shift 2 ;;
        --out) out="$2"; shift 2 ;;
        --verify) verify=1; shift ;;
        -h|--help) sed -n '2,23p' "$0"; exit 0 ;;
        *) echo "capture-room-wire: unknown argument $1" >&2; exit 2 ;;
    esac
done
for version in $versions; do
    case "$version" in 1|2) ;; *) echo "capture-room-wire: no scene for version $version" >&2; exit 2 ;; esac
done
if [ -n "$out" ] && [ "$versions" = "1 2" ]; then
    echo "capture-room-wire: --out needs --version" >&2
    exit 2
fi

capture() {
    local version="$1" dest="$2"
    mkdir -p "$dest"
    (
        cd "$root"
        case "$version" in
            1)
                RUSTAIN_CAPTURE_ROOM_WIRE="$dest" cargo test \
                    --features p2p,p2p-test-utils,relay-server \
                    --test p2p room_boundary::room_wire::capture_room_wire \
                    -- --ignored --exact --test-threads=1 ;;
            2)
                RUSTAIN_WRITE_ROOM_WIRE="$dest" cargo test --lib -- room_wire_capture ;;
        esac
    )
}

for version in $versions; do
    fixtures="$root/tests/fixtures/room_wire/v$version"
    [ "$version" = 2 ] && fixtures="$root/tests/fixtures/room_wire/talk-v2"
    if [ "$verify" = 1 ]; then
        scratch="$(mktemp -d)"
        trap 'rm -rf "$scratch"' EXIT
        capture "$version" "$scratch/first"
        capture "$version" "$scratch/second"
        diff -r "$scratch/first" "$scratch/second"
        echo "capture-room-wire: v$version: two captures are byte-identical"
        diff -r "$scratch/first" "$fixtures"
        echo "capture-room-wire: v$version: and identical to $fixtures"
    else
        capture "$version" "${out:-$fixtures}"
        echo "capture-room-wire: wrote ${out:-$fixtures}"
    fi
done
