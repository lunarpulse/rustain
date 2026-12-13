#!/usr/bin/env bash
# Linux locked release measurements at base 1943331f, rustc 1.98.1, mold:
# four-feature B4 38,012,720 B; +telegram 39,234,072 B (+1,221,352);
# +cron 38,165,896 B (+153,176); shipped six-feature B6 39,386,672 B
# (+1,373,952). B6 exceeded the 38 MiB fit threshold 39,321,600 B, so D-25
# applied the 40 MiB NFR9 ceiling; the reserve was calculated for B6 + 65,536 B:
# 1,966,080 B, a 39,976,960 B warning limit.
# Owner decision 2026-12-13: 40 MiB is a target/reference that is measured and
# reported per release, no longer a gate. Crossing the reserve limit or the 40 MiB
# reference prints a `::warning::` annotation (and a job-summary line) and exits 0.
# A missing binary is still an error.
set -euo pipefail

NFR9_CEILING_BYTES=41943040
RESERVED_HEADROOM_BYTES=1966080

if [ "$#" -ne 1 ] || [ ! -f "$1" ]; then
    echo "Usage: $0 <release-binary>" >&2
    exit 1
fi

# -L measures the file a symlink names; GNU stat first, BSD (macOS) fallback.
SIZE=$(stat -L -c%s -- "$1" 2>/dev/null || stat -L -f%z -- "$1")
LIMIT=$((NFR9_CEILING_BYTES - RESERVED_HEADROOM_BYTES))
echo "Binary size: ${SIZE} bytes; reserve warning limit: ${LIMIT} bytes; 40 MiB reference (NFR9): ${NFR9_CEILING_BYTES} bytes"
SUMMARY="Binary size ${SIZE} bytes (delta vs the 40 MiB reference ${NFR9_CEILING_BYTES} bytes: $((SIZE - NFR9_CEILING_BYTES)))"
if [ "$SIZE" -gt "$NFR9_CEILING_BYTES" ]; then
    echo "::warning title=NFR9 size reference::40 MiB reference exceeded (${SIZE} > ${NFR9_CEILING_BYTES} bytes, +$((SIZE - NFR9_CEILING_BYTES)) bytes); reported, not a gate (owner decision 2026-12-13)"
fi
if [ "$SIZE" -gt "$LIMIT" ]; then
    echo "::warning title=Size reserve::RESERVED_HEADROOM_BYTES=${RESERVED_HEADROOM_BYTES} crossed (${SIZE} > ${LIMIT} bytes); $((SIZE - NFR9_CEILING_BYTES)) bytes relative to the 40 MiB reference (negative = headroom)"
fi
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    echo "${SUMMARY}" >>"$GITHUB_STEP_SUMMARY"
fi
