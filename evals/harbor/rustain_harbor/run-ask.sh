#!/usr/bin/env bash
# Runs one `rustain ask` turn in the current directory (the task workspace).
#
# usage: run-ask.sh <logs-dir> <instruction-file>
#
# The provider key arrives as a private file named by RUSTAIN_HARBOR_KEY_FILE;
# RUSTAIN_HARBOR_KEY_ENV names the variable rustain reads it from.
# RUSTAIN_HARBOR_MAX_COST, when set, becomes `--max-cost`. The run uses no
# rustain sandbox (`--sandbox-adapter noop`): the task container isolates it.
#
# stdout of rustain (stream-json) goes to <logs-dir>/rustain.stream.jsonl and
# stderr to <logs-dir>/rustain.stderr.txt. Only this trial's session files are
# collected from its private external store. Exit status: rustain's, or 3 when
# rustain succeeded and a session could not be collected.
set -uo pipefail

logs="$1"
instruction_file="$2"

if [ -n "${RUSTAIN_HARBOR_KEY_FILE:-}" ]; then
    export "${RUSTAIN_HARBOR_KEY_ENV:?}=$(<"$RUSTAIN_HARBOR_KEY_FILE")"
    rm -f -- "$RUSTAIN_HARBOR_KEY_FILE"
fi

# The container's work tree can be on overlayfs, which the session store
# doesn't support. Use a private local tmpfs for this offline-sandbox trial.
data_dir="$(mktemp -d /dev/shm/rustain-harbor.XXXXXXXX)" || exit 3
if ! mkdir -m 700 -- "$data_dir/raw-logs"; then
    rmdir -- "$data_dir"
    exit 3
fi

# Terminal-Bench tasks install packages in their container; the evaluation
# is sandbox off, container-isolated, with a private session data root.
ask=(rustain ask --yolo --sandbox-adapter noop --output-format stream-json)
[ -n "${RUSTAIN_HARBOR_MAX_COST:-}" ] && ask+=(--max-cost "$RUSTAIN_HARBOR_MAX_COST")
RUSTAIN_DATA_DIR="$data_dir" RUSTAIN_LOG_PATH="$data_dir/raw-logs/rustain.log" \
    "${ask[@]}" "$(cat "$instruction_file")" \
    >"$data_dir/raw-logs/rustain.stream.jsonl" 2>"$data_dir/raw-logs/rustain.stderr.txt"
status=$?

# The collector exports only sanitized files. On failure it retains its
# sanitized staging copy, not the raw trial data or task-supplied path names.
python3 "${BASH_SOURCE[0]%/*}/collect-session-logs.py" "$logs" "$data_dir"
collection_status=$?
if ! rm -r --one-file-system -- "$data_dir" 2>/dev/null; then
    echo "run-ask.sh: unable to remove private trial data" >&2
    collection_status=3
fi
if [ "$status" = 0 ] && [ "$collection_status" != 0 ]; then
    exit 3
fi
exit "$status"
