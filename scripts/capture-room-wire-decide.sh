#!/usr/bin/env bash
# Capture bundles, conflicts and decisions (room protocol version 6, Story 28.4) into
# tests/fixtures/room_wire/6/.
#
# Like `capture-room-wire-items.sh`, a capture is a deliberate act: it builds one room through
# the real store from fixed seeds and a fixed clock, with a conflict between two markers, a
# candidate that names both in `resolves`, two members' positions, a bundle that is sent back and
# posted again, a decision about the conflict, a decision about the disagreement and the accept
# of the second revision, and folds the two races of the decisions (the creator against a
# co-operator, an accept against a send-back) in both arrival orders. The test that guards the
# fixtures (`decide_wire_fixtures_hold`) never writes; only the ignored test
# `capture_decide_wire` does, and only where RUSTAIN_CAPTURE_ROOM_WIRE names. A second capture
# is byte-identical (`--verify` proves it). The directory is `6/`, not `v6/`: the guard of
# `v<N>/` expects the six files and the eight frame kinds of a captured version 1.
#
# usage: scripts/capture-room-wire-decide.sh [--out DIR] [--verify]
#
#   --out DIR     where to write (default tests/fixtures/room_wire/6)
#   --verify      capture twice into temporary directories and fail unless both are identical
#                 to each other and to the directory the fixtures live in; writes nothing there
#
# Run one cargo at a time. CARGO_TARGET_DIR is taken from the environment.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
fixtures="$root/tests/fixtures/room_wire/6"
out=""
verify=0
while [ $# -gt 0 ]; do
    case "$1" in
        --out) out="$2"; shift 2 ;;
        --verify) verify=1; shift ;;
        -h|--help) sed -n '2,22p' "$0"; exit 0 ;;
        *) echo "capture-room-wire-decide: unknown argument $1" >&2; exit 2 ;;
    esac
done

capture() {
    local dest="$1"
    mkdir -p "$dest"
    (
        cd "$root"
        RUSTAIN_CAPTURE_ROOM_WIRE="$dest" cargo test \
            --features p2p,p2p-test-utils,relay-server \
            --test p2p "room_boundary::room_wire::decide_capture::capture_decide_wire" \
            -- --ignored --exact --test-threads=1
    )
}

if [ "$verify" = 1 ]; then
    scratch="$(mktemp -d)"
    trap 'rm -rf "$scratch"' EXIT
    capture "$scratch/first"
    capture "$scratch/second"
    diff -r "$scratch/first" "$scratch/second"
    echo "capture-room-wire-decide: two captures are byte-identical"
    diff -r "$scratch/first" "$fixtures"
    echo "capture-room-wire-decide: and identical to $fixtures"
else
    dest="${out:-$fixtures}"
    capture "$dest"
    echo "capture-room-wire-decide: wrote $dest"
fi
