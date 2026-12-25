#!/usr/bin/env bash
# Capture the room after its creator (room protocol version 3, Story 28.8, A9) into
# tests/fixtures/room_wire/outlives-v3/.
#
# Like `capture-room-wire.sh`, a capture is a deliberate act: it builds one room of several
# hosts through the real store from fixed seeds and a fixed clock, folds the two races in both
# arrival orders, and sends the frames this profile adds over real iroh QUIC. The test that
# guards the fixtures (`outlives_wire_fixtures_hold`) never writes; only the ignored test
# `capture_outlives_wire` does, and only where RUSTAIN_CAPTURE_ROOM_WIRE names. A second
# capture is byte-identical (`--verify` proves it). The directory is not `v3/`: the guard of
# `v<N>/` expects the six files and the eight frame kinds of a captured version 1.
#
# usage: scripts/capture-room-wire-outlives.sh [--out DIR] [--verify]
#
# Run one cargo at a time. CARGO_TARGET_DIR is taken from the environment.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
out=""
verify=0
while [ $# -gt 0 ]; do
    case "$1" in
        --out) out="$2"; shift 2 ;;
        --verify) verify=1; shift ;;
        -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
        *) echo "capture-room-wire-outlives: unknown argument $1" >&2; exit 2 ;;
    esac
done
fixtures="$root/tests/fixtures/room_wire/outlives-v3"
out="${out:-$fixtures}"

capture() {
    local dest="$1"
    mkdir -p "$dest"
    (
        cd "$root"
        RUSTAIN_CAPTURE_ROOM_WIRE="$dest" cargo test \
            --features p2p,p2p-test-utils,relay-server \
            --test p2p room_boundary::room_wire::outlives_capture::capture_outlives_wire \
            -- --ignored --exact --test-threads=1
    )
}

if [ "$verify" = 1 ]; then
    scratch="$(mktemp -d)"
    trap 'rm -rf "$scratch"' EXIT
    capture "$scratch/first"
    capture "$scratch/second"
    diff -r "$scratch/first" "$scratch/second"
    echo "capture-room-wire-outlives: two captures are byte-identical"
    diff -r "$scratch/first" "$fixtures"
    echo "capture-room-wire-outlives: and identical to $fixtures"
else
    capture "$out"
    echo "capture-room-wire-outlives: wrote $out"
fi
