#!/usr/bin/env bash
# Capture spend and stop (room protocol version 8, Story 28.6) into
# tests/fixtures/room_wire/spend-v8/.
#
# Like `capture-room-wire-approvals.sh`, a capture is a deliberate act: it builds one room through
# the real store from fixed seeds and a fixed clock (both dimensions in the budget, two cumulative
# reports of one feed, a report with the money unknown, a feed with none, an own limit and its
# attestation, thirty item chats with the length close and the opener's reopen, a wake hold and its
# release), folds it, and sends a push frame of each of the seven new kinds over real iroh QUIC to a
# real host that decodes it. The spend is a harmless synthetic figure. The test that guards the
# fixtures (`spend_wire_fixtures_hold`) never writes; only the ignored test `capture_spend_wire`
# does, and only where RUSTAIN_CAPTURE_ROOM_WIRE names. A second capture is byte-identical
# (`--verify` proves it). The relay path is not part of this capture: the family sends over direct
# loopback QUIC with the relay disabled.
#
# usage: scripts/capture-room-wire-spend.sh [--out DIR] [--verify]
#
#   --out DIR     where to write (default tests/fixtures/room_wire/spend-v8)
#   --verify      capture twice into temporary directories and fail unless both are identical
#                 to each other and to the directory the fixtures live in; writes nothing there
#
# Run one cargo at a time. CARGO_TARGET_DIR is taken from the environment.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
fixtures="$root/tests/fixtures/room_wire/spend-v8"
out=""
verify=0
while [ $# -gt 0 ]; do
    case "$1" in
        --out) out="$2"; shift 2 ;;
        --verify) verify=1; shift ;;
        -h|--help) sed -n '2,24p' "$0"; exit 0 ;;
        *) echo "capture-room-wire-spend: unknown argument $1" >&2; exit 2 ;;
    esac
done

capture() {
    local dest="$1"
    mkdir -p "$dest"
    (
        cd "$root"
        RUSTAIN_CAPTURE_ROOM_WIRE="$dest" cargo test \
            --features p2p,p2p-test-utils,relay-server \
            --test p2p "room_boundary::room_wire::spend_capture::capture_spend_wire" \
            -- --ignored --exact --test-threads=1
    )
}

if [ "$verify" = 1 ]; then
    scratch="$(mktemp -d)"
    trap 'rm -rf "$scratch"' EXIT
    capture "$scratch/first"
    capture "$scratch/second"
    diff -r "$scratch/first" "$scratch/second"
    echo "capture-room-wire-spend: two captures are byte-identical"
    diff -r "$scratch/first" "$fixtures"
    echo "capture-room-wire-spend: and identical to $fixtures"
else
    dest="${out:-$fixtures}"
    capture "$dest"
    echo "capture-room-wire-spend: wrote $dest"
fi
