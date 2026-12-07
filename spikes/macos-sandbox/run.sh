#!/bin/bash
# 23.5 macOS sandbox spike driver (bash 3.2 compatible, no sudo, no network, no cargo).
#
#   run.sh EVIDENCE_DIR
#
# Environment:
#   EXPECT_MAJOR   macOS product major required ("15", or "any" for an informational leg)
#   EXPECT_ARCH    "arm64", "x86_64" or "any"
#   EXPECTED_SHA   full SHA the checked-out HEAD must equal (empty: only HEAD is recorded)
#   SPIKE_LABEL    runner label, recorded only
#
# Exit: 0 every variant demonstrated; 2 gate/harness error; 3 at least one variant is not
# demonstrated (the evidence is still complete and uploaded by the workflow).
set -u

HERE=$(cd "$(dirname "$0")" && pwd -P)
OUT=$1
mkdir -p "$OUT" || exit 2
OUT=$(cd "$OUT" && pwd -P)
EXPECT_MAJOR=${EXPECT_MAJOR:-15}
EXPECT_ARCH=${EXPECT_ARCH:-any}
EXPECTED_SHA=${EXPECTED_SHA:-}
SPIKE_LABEL=${SPIKE_LABEL:-unknown}

clean() { printf '%s' "$1" | tr -d '"\\' | tr '\n' ' '; }
gate_fail() {
  echo "GATE FAILED: $1" >&2
  printf '{"gate":"failed","reason":"%s"}\n' "$(clean "$1")" > "$OUT/gate.json"
  printf '# macOS sandbox spike\n\nGate failed before any experiment ran: %s\n\nNo result. Nothing is demonstrated.\n' "$(clean "$1")" > "$OUT/summary.md"
  exit 2
}

[ "$(uname -s)" = "Darwin" ] || gate_fail "not Darwin"

# ---- environment identity ----
PRODUCT=$(sw_vers -productVersion)
BUILD=$(sw_vers -buildVersion)
MAJOR=${PRODUCT%%.*}
MACHINE=$(uname -m)
UNAME=$(uname -srm)
if TRANS=$(sysctl -n sysctl.proc_translated 2>/dev/null); then TRANS_STATE=$TRANS; else TRANS_STATE=absent; fi
SDKV=$(xcrun --show-sdk-version 2>/dev/null || echo unknown)
CCT=$(xcrun clang -dumpmachine 2>/dev/null || echo unknown)
HEAD_SHA=$(git -C "$HERE" rev-parse HEAD 2>/dev/null || echo unknown)
cat > "$OUT/env.json" <<JSON
{"label":"$(clean "$SPIKE_LABEL")","product_version":"$(clean "$PRODUCT")","build":"$(clean "$BUILD")","uname":"$(clean "$UNAME")","machine":"$(clean "$MACHINE")","translated":"$(clean "$TRANS_STATE")","sdk_version":"$(clean "$SDKV")","compiler_target":"$(clean "$CCT")","head_sha":"$(clean "$HEAD_SHA")","expected_sha":"$(clean "$EXPECTED_SHA")","image_os":"$(clean "${ImageOS:-}")","image_version":"$(clean "${ImageVersion:-}")","run_id":"$(clean "${GITHUB_RUN_ID:-}")","run_attempt":"$(clean "${GITHUB_RUN_ATTEMPT:-}")","ref":"$(clean "${GITHUB_REF:-}")"}
JSON

if [ -n "$EXPECTED_SHA" ] && [ "$HEAD_SHA" != "$EXPECTED_SHA" ]; then gate_fail "HEAD $HEAD_SHA is not the approved SHA"; fi
if [ "$EXPECT_MAJOR" != "any" ] && [ "$MAJOR" != "$EXPECT_MAJOR" ]; then gate_fail "macOS major $MAJOR, expected $EXPECT_MAJOR"; fi
if [ "$EXPECT_ARCH" != "any" ] && [ "$MACHINE" != "$EXPECT_ARCH" ]; then gate_fail "architecture $MACHINE, expected $EXPECT_ARCH"; fi
if [ "$TRANS_STATE" = "1" ]; then gate_fail "process is running under Rosetta translation"; fi
# absent key is the documented native-Intel answer; on Apple silicon it is a probe error
if [ "$TRANS_STATE" = "absent" ] && [ "$MACHINE" = "arm64" ]; then gate_fail "sysctl.proc_translated probe failed on arm64"; fi

# ---- build (host toolchain only; nothing downloaded) ----
RUN=$(mktemp -d "${TMPDIR:-/tmp}/rustain-spike.XXXXXX") || gate_fail "mktemp failed"
RUN=$(cd "$RUN" && pwd -P)
BIN="$RUN/bin"
mkdir -p "$BIN" "$OUT/build"
cleanup() { rm -rf "$RUN"; }
trap cleanup EXIT

xcrun clang -Wall -Wextra -o "$BIN/spike" "$HERE/src/spike.c" > "$OUT/build/compile-spike.txt" 2>&1 || {
  cat "$OUT/build/compile-spike.txt" >&2
  gate_fail "spike.c did not compile"
}
xcrun clang -Wall -o "$BIN/decl_probe" "$HERE/src/decl_probe.c" > "$OUT/build/compile-decl-probe.txt" 2>&1
echo "link_exit=$?" >> "$OUT/build/compile-decl-probe.txt"
SDKROOT_PATH=$(xcrun --show-sdk-path 2>/dev/null)
grep -n "sandbox_init\|API_DEPRECATED\|DEPRECATED" "$SDKROOT_PATH/usr/include/sandbox.h" > "$OUT/build/sdk-sandbox-h.txt" 2>&1
man -w sandbox-exec > "$OUT/build/sandbox-exec-man-path.txt" 2>&1

# entitled helper: ad-hoc signature only, never a release identity; tampered copy for the negative control
cp "$BIN/spike" "$BIN/spike-entitled"
codesign --force --sign - --identifier com.rustain.spike.helper \
  --entitlements "$HERE/entitlements-app-sandbox.plist" "$BIN/spike-entitled" > "$OUT/build/codesign-sign.txt" 2>&1
echo "sign_exit=$?" >> "$OUT/build/codesign-sign.txt"
codesign --verify --strict --verbose=2 "$BIN/spike-entitled" > "$OUT/build/codesign-verify.txt" 2>&1
echo "verify_exit=$?" >> "$OUT/build/codesign-verify.txt"
codesign -d --entitlements :- "$BIN/spike-entitled" > "$OUT/build/entitlements-effective.xml" 2>&1
cp "$HERE/entitlements-app-sandbox.plist" "$OUT/build/entitlements-requested.plist"
cp "$BIN/spike-entitled" "$BIN/spike-tampered"
SZ=$(wc -c < "$BIN/spike-tampered" | tr -d ' ')
printf '\377\377' | dd of="$BIN/spike-tampered" bs=1 seek=$((SZ / 4)) conv=notrunc 2>/dev/null
{
  for f in spike spike-entitled spike-tampered decl_probe; do
    printf '%s: ' "$f"
    file "$BIN/$f" | sed "s#^$BIN/##"
    lipo -archs "$BIN/$f" 2>&1
  done
} > "$OUT/build/executable-architecture.txt" 2>&1
shasum -a 256 "$HERE/src/spike.c" "$HERE/src/decl_probe.c" "$HERE/entitlements-app-sandbox.plist" "$HERE/run.sh" \
  | sed "s#$HERE/##" > "$OUT/build/source-sha256.txt"

# ---- experiments: each variant is independent; nothing falls back to another path ----
STATUS=0
for V in c-api sandbox-exec app-sandbox; do
  mkdir -p "$OUT/$V" "$RUN/$V"
  "$BIN/spike" supervise "$V" "$OUT" "$RUN/$V" "$BIN" > "$OUT/$V/supervisor.log" 2>&1
  echo "$?" > "$OUT/$V/supervisor-exit"
  if [ ! -s "$OUT/$V/result.json" ]; then
    printf '{"variant":"%s","verdict":"unproved","controls_ok":false,"ok":0,"failed":0,"unproved":1,"not_run":0,"first_failure":{"phase":"harness","id":"no-result"},"limitations":["supervisor produced no result.json"]}\n' "$V" > "$OUT/$V/result.json"
  fi
  # a verdict of demonstrated is only believed with every control and no gap
  if grep -q '"verdict":"demonstrated"' "$OUT/$V/result.json"; then
    if ! grep -q '"controls_ok":true' "$OUT/$V/result.json" || ! grep -q '"unproved":0' "$OUT/$V/result.json" \
       || ! grep -q '"not_run":0' "$OUT/$V/result.json" || ! grep -q '"failed":0' "$OUT/$V/result.json"; then
      sed 's/"verdict":"demonstrated"/"verdict":"unproved"/' "$OUT/$V/result.json" > "$OUT/$V/result.json.tmp" \
        && mv "$OUT/$V/result.json.tmp" "$OUT/$V/result.json"
    fi
  fi
done
HOME_DIR=${HOME:-/nonexistent}
ls "$HOME_DIR/Library/Containers" 2>/dev/null | grep rustain > "$OUT/app-sandbox/container-listing.txt" || true

# ---- cleanup oracle: any process still carrying the run directory in its argv fails the run ----
LEFT=$(ps -axo pid=,command= | grep -F "$RUN" | grep -v grep | grep -v "run.sh" || true)
if [ -n "$LEFT" ]; then
  printf '%s\n' "$LEFT" > "$OUT/cleanup-survivors.txt"
  CLEAN=false
else
  : > "$OUT/cleanup-survivors.txt"
  CLEAN=true
fi

# ---- summary: a variant is only called demonstrated when its controls and every case held ----
{
  echo "# macOS sandbox spike"
  echo
  echo "- macOS $PRODUCT ($BUILD), \`$UNAME\`, translation=$TRANS_STATE, SDK $SDKV, target $CCT"
  echo "- HEAD \`$HEAD_SHA\`, label \`$SPIKE_LABEL\`, owned-process cleanup clean: $CLEAN"
  echo
  echo "| variant | verdict | controls ok | ok | failed | unproved | not run | first failure |"
  echo "|---|---|---|---|---|---|---|---|"
} > "$OUT/summary.md"
ALL_DEMONSTRATED=true
SUMJSON='['
SEP=''
for V in c-api sandbox-exec app-sandbox; do
  R="$OUT/$V/result.json"
  VERDICT=$(sed -n 's/.*"verdict":"\([a-z]*\)".*/\1/p' "$R")
  CTRL=$(sed -n 's/.*"controls_ok":\([a-z]*\).*/\1/p' "$R")
  NOK=$(sed -n 's/.*"ok":\([0-9]*\),"failed".*/\1/p' "$R")
  NF=$(sed -n 's/.*"failed":\([0-9]*\).*/\1/p' "$R")
  NU=$(sed -n 's/.*"unproved":\([0-9]*\).*/\1/p' "$R")
  NN=$(sed -n 's/.*"not_run":\([0-9]*\).*/\1/p' "$R")
  FF=$(sed -n 's/.*"first_failure":{"phase":"\([^"]*\)","id":"\([^"]*\)"}.*/\1:\2/p' "$R")
  [ "$VERDICT" = "demonstrated" ] || ALL_DEMONSTRATED=false
  [ "$CLEAN" = "true" ] || ALL_DEMONSTRATED=false
  echo "| $V | $VERDICT | $CTRL | $NOK | $NF | $NU | $NN | $FF |" >> "$OUT/summary.md"
  SUMJSON="$SUMJSON$SEP{\"variant\":\"$V\",\"verdict\":\"$VERDICT\",\"controls_ok\":\"$CTRL\"}"
  SEP=','
done
SUMJSON="$SUMJSON]"
{
  echo
  echo "Verdicts: demonstrated (every control and case held on this build), refuted (a required case failed with controls intact), unproved (a control, case or observation is missing, or identity-bound signalling is not shown)."
  echo "This leg is evidence for one macOS build and one architecture. It approves no backend; only the same path demonstrated on both macOS 15 architectures can be recommended, and the owner decides."
} >> "$OUT/summary.md"
printf '{"cleanup_clean":%s,"variants":%s}\n' "$CLEAN" "$SUMJSON" > "$OUT/summary.json"

# ---- sanitize: no run paths, home paths or runner user names in the artifact ----
find "$OUT" -type f | while read -r F; do
  sed "s#$RUN#<RUN>#g; s#$HOME_DIR#<HOME>#g" "$F" > "$F.san" && mv "$F.san" "$F"
done

[ "$ALL_DEMONSTRATED" = "true" ] || STATUS=3
exit $STATUS
