#!/usr/bin/env bash
# Capture the room wire and the room objects of one protocol version (Story 28.1, Task 0b,
# RR-281-9) into tests/fixtures/room_wire/v<N>/.
#
# A capture is a deliberate act: it drives one room of several hosts over real iroh QUIC from
# fixed seeds and a fixed clock, and writes the exact bytes. The test that guards the fixtures
# (`room_wire_fixtures_hold`) never writes; only the ignored test `capture_room_wire` does, and
# only where RUSTAIN_CAPTURE_ROOM_WIRE names. Nothing in a fixture depends on the host, the
# time or the revision, so a second capture is byte-identical (`--verify` proves it).
#
# usage: scripts/capture-room-wire.sh [--version N] [--out DIR] [--verify]
#
#   --version N   the room protocol version to capture (default 1; the capturing test knows
#                 version 1 only, a later version teaches it its own scene first)
#   --out DIR     where to write (default tests/fixtures/room_wire/v<N>)
#   --verify      capture twice into temporary directories and fail unless both are identical
#                 to each other and to the directory the fixtures live in; writes nothing there
#
# Run one cargo at a time. CARGO_TARGET_DIR is taken from the environment.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
version=1
out=""
verify=0
while [ $# -gt 0 ]; do
    case "$1" in
        --version) version="$2"; shift 2 ;;
        --out) out="$2"; shift 2 ;;
        --verify) verify=1; shift ;;
        -h|--help) sed -n '2,19p' "$0"; exit 0 ;;
        *) echo "capture-room-wire: unknown argument $1" >&2; exit 2 ;;
    esac
done
if [ "$version" != "1" ]; then
    echo "capture-room-wire: only version 1 has a scene to capture" >&2
    exit 2
fi
fixtures="$root/tests/fixtures/room_wire/v$version"
out="${out:-$fixtures}"

capture() {
    local dest="$1"
    mkdir -p "$dest"
    (
        cd "$root"
        RUSTAIN_CAPTURE_ROOM_WIRE="$dest" cargo test \
            --features p2p,p2p-test-utils,relay-server \
            --test p2p room_boundary::room_wire::capture_room_wire \
            -- --ignored --exact --test-threads=1
    )
}

if [ "$verify" = 1 ]; then
    scratch="$(mktemp -d)"
    trap 'rm -rf "$scratch"' EXIT
    capture "$scratch/first"
    capture "$scratch/second"
    diff -r "$scratch/first" "$scratch/second"
    echo "capture-room-wire: two captures are byte-identical"
    diff -r "$scratch/first" "$fixtures"
    echo "capture-room-wire: and identical to $fixtures"
else
    capture "$out"
    echo "capture-room-wire: wrote $out"
fi
