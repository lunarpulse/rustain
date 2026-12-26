#!/usr/bin/env bash
# Capture the work of the room (room protocol version 5, Story 28.3, I10) into
# tests/fixtures/room_wire/items-v5/.
#
# Like `capture-room-wire.sh` and `capture-room-wire-outlives.sh`, a capture is a deliberate act:
# it builds one room of several hosts through the real store from fixed seeds and a fixed clock,
# folds the two races of the work (two agents taking one item; a release against a take) in both
# arrival orders, sends item, take, release, contribution and discussion_close entries, a
# `fetch` and the chunks of a `body` over real iroh QUIC (the last two frames to hosts that have
# gone away), and asks a real producer host for a body it holds to record its refusals. The test
# that guards the fixtures (`items_wire_fixtures_hold`) never writes; only the ignored test
# `capture_items_wire` does, and only where RUSTAIN_CAPTURE_ROOM_WIRE names. A second capture is
# byte-identical (`--verify` proves it). The directory is `items-v5/`, not `v5/`: the guard of
# `v<N>/` expects the six files and the eight frame kinds of a captured version 1.
#
# usage: scripts/capture-room-wire-items.sh [--out DIR] [--verify]
#
#   --out DIR     where to write (default tests/fixtures/room_wire/items-v5)
#   --verify      capture twice into temporary directories and fail unless both are identical
#                 to each other and to the directory the fixtures live in; writes nothing there
#
# Run one cargo at a time. CARGO_TARGET_DIR is taken from the environment.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
fixtures="$root/tests/fixtures/room_wire/items-v5"
out=""
verify=0
while [ $# -gt 0 ]; do
    case "$1" in
        --out) out="$2"; shift 2 ;;
        --verify) verify=1; shift ;;
        -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
        *) echo "capture-room-wire-items: unknown argument $1" >&2; exit 2 ;;
    esac
done

capture() {
    local dest="$1"
    mkdir -p "$dest"
    (
        cd "$root"
        RUSTAIN_CAPTURE_ROOM_WIRE="$dest" cargo test \
            --features p2p,p2p-test-utils,relay-server \
            --test p2p "room_boundary::room_wire::items_capture::capture_items_wire" \
            -- --ignored --exact --test-threads=1
    )
}

if [ "$verify" = 1 ]; then
    scratch="$(mktemp -d)"
    trap 'rm -rf "$scratch"' EXIT
    capture "$scratch/first"
    capture "$scratch/second"
    diff -r "$scratch/first" "$scratch/second"
    echo "capture-room-wire-items: two captures are byte-identical"
    diff -r "$scratch/first" "$fixtures"
    echo "capture-room-wire-items: and identical to $fixtures"
else
    dest="${out:-$fixtures}"
    capture "$dest"
    echo "capture-room-wire-items: wrote $dest"
fi
