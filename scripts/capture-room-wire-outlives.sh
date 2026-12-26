#!/usr/bin/env bash
# Capture the room after its creator (room protocol version 3, Story 28.8, A9) into
# tests/fixtures/room_wire/outlives-v3/ and the talking room that outlives its creator (version
# 4) into tests/fixtures/room_wire/merged-v4/.
#
# Like `capture-room-wire.sh`, a capture is a deliberate act: it builds one room of several
# hosts through the real store from fixed seeds and a fixed clock, folds the two races in both
# arrival orders, and sends the frames the profile adds over real iroh QUIC. The tests that
# guard the fixtures (`outlives_wire_fixtures_hold`, `merged_wire_fixtures_hold`) never write;
# only the ignored tests `capture_outlives_wire` and `capture_merged_wire` do, and only where
# RUSTAIN_CAPTURE_ROOM_WIRE names. A second capture is byte-identical (`--verify` proves it).
# The directories are not `v3/` and `v4/`: the guard of `v<N>/` expects the six files and the
# eight frame kinds of a captured version 1.
#
# usage: scripts/capture-room-wire-outlives.sh [--version 3|4] [--out DIR] [--verify]
#
#   --version N   capture only version N (default: both)
#   --out DIR     where to write (default the version's own directory); one version only
#   --verify      capture twice into temporary directories and fail unless both are identical
#                 to each other and to the directories the fixtures live in; writes nothing there
#
# Run one cargo at a time. CARGO_TARGET_DIR is taken from the environment.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
versions="3 4"
out=""
verify=0
while [ $# -gt 0 ]; do
    case "$1" in
        --version) versions="$2"; shift 2 ;;
        --out) out="$2"; shift 2 ;;
        --verify) verify=1; shift ;;
        -h|--help) sed -n '2,21p' "$0"; exit 0 ;;
        *) echo "capture-room-wire-outlives: unknown argument $1" >&2; exit 2 ;;
    esac
done
for version in $versions; do
    case "$version" in 3|4) ;; *) echo "capture-room-wire-outlives: no scene for version $version" >&2; exit 2 ;; esac
done
if [ -n "$out" ] && [ "$versions" = "3 4" ]; then
    echo "capture-room-wire-outlives: --out needs --version" >&2
    exit 2
fi

directory_of() {
    case "$1" in
        3) echo "$root/tests/fixtures/room_wire/outlives-v3" ;;
        4) echo "$root/tests/fixtures/room_wire/merged-v4" ;;
    esac
}

capture() {
    local version="$1" dest="$2" name
    case "$version" in
        3) name=capture_outlives_wire ;;
        4) name=capture_merged_wire ;;
    esac
    mkdir -p "$dest"
    (
        cd "$root"
        RUSTAIN_CAPTURE_ROOM_WIRE="$dest" cargo test \
            --features p2p,p2p-test-utils,relay-server \
            --test p2p "room_boundary::room_wire::outlives_capture::$name" \
            -- --ignored --exact --test-threads=1
    )
}

for version in $versions; do
    fixtures="$(directory_of "$version")"
    if [ "$verify" = 1 ]; then
        scratch="$(mktemp -d)"
        capture "$version" "$scratch/first"
        capture "$version" "$scratch/second"
        diff -r "$scratch/first" "$scratch/second"
        echo "capture-room-wire-outlives: version $version: two captures are byte-identical"
        diff -r "$scratch/first" "$fixtures"
        echo "capture-room-wire-outlives: version $version: and identical to $fixtures"
        rm -rf "$scratch"
    else
        dest="${out:-$fixtures}"
        capture "$version" "$dest"
        echo "capture-room-wire-outlives: version $version: wrote $dest"
    fi
done
