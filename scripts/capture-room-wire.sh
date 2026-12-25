#!/usr/bin/env bash
# Rewrite the pinned bytes of the entries a room of version 2 adds (Story 28.2) from this
# build: tests/fixtures/room_wire/2/*.json, and the named model block in
# tests/fixtures/room_wire/2/named_block.txt. Review the diff before committing: a changed
# byte is a change of the wire.
set -euo pipefail
cd "$(dirname "$0")/.."
RUSTAIN_WRITE_ROOM_WIRE=1 cargo test --lib -- room_wire_capture
