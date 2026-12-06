#!/bin/bash
# Disposable, uniquely mounted APFS volume for macOS CI steps whose product code
# refuses a data directory that has more than one mount alias (D-44) or an
# extended ACL on any ancestor (record_authority). The shared user volume has
# both problems on hosted runners: "/" and /System/Volumes/Data share a device
# id, and /Users/runner can carry `group:everyone deny delete` (macos-15 arm64).
#
# Usage:
#   macos-dedicated-volume.sh attach <size-gb>   create + attach, export to $GITHUB_ENV:
#                                                RUSTAIN_VOL_SCRATCH      scratch directory (image + mount point)
#                                                RUSTAIN_VOL_DATA_PARENT  runner-owned 0700 directory on the volume
#   macos-dedicated-volume.sh detach             detach (no -force) and remove what attach created;
#                                                a no-op when attach never started
#   macos-dedicated-volume.sh ancestors <path>   print `ls -lde@` for <path> and every ancestor
#
# The scratch directory is under /private/var/tmp (the macOS counterpart of Linux /var/tmp): never under
# $HOME (ACL), and never under /tmp or $TMPDIR, which are sandbox writable roots that the session
# store refuses to overlap (D-44). No sudo.
# bash 3.2 compatible (macOS /bin/bash).
set -euo pipefail
umask 077

fail() { echo "::error::$1"; exit 1; }

ancestors() {
  local p="$1"
  while :; do
    ls -lde@ "$p" || true
    [ "$p" = / ] && break
    p="$(dirname "$p")"
  done
}

# Scratch is still a canonical, runner-owned, private, non-symlink directory.
scratch_ok() {
  [[ -d "$scratch" && ! -L "$scratch" && -O "$scratch" ]] || return 1
  local canon mode
  canon="$(cd "$scratch" && pwd -P)" || return 1
  mode="$(stat -f %Lp "$scratch")" || return 1
  [[ "$canon" == "$scratch" && "$mode" == 700 ]]
}

# Prints "attached" (exactly one entry for $image whose only mount point is
# $mnt) or "absent" (no entry); any hdiutil/parser error or other shape fails.
attach_state() {
  hdiutil info -plist | python3 -c '
import plistlib, sys
img, mnt = sys.argv[1:]
m = [i for i in plistlib.loads(sys.stdin.buffer.read())["images"] if i.get("image-path") == img]
if not m:
    print("absent")
elif len(m) == 1 and [e["mount-point"] for e in m[0].get("system-entities", []) if e.get("mount-point")] == [mnt]:
    print("attached")
else:
    sys.exit("unexpected attachment state for " + img)
' "$image" "$mnt"
}

# Prints the whole-disk device (/dev/diskN) the image is attached as, nothing when it
# is not attached, whether or not its volume is still mounted; any other shape fails.
image_device() {
  hdiutil info -plist | python3 -c '
import plistlib, re, sys
img = sys.argv[1]
m = [i for i in plistlib.loads(sys.stdin.buffer.read())["images"] if i.get("image-path") == img]
if len(m) > 1:
    sys.exit("unexpected attachment state for " + img)
for i in m:
    devs = [e["dev-entry"] for e in i.get("system-entities", []) if re.fullmatch(r"/dev/disk[0-9]+", e.get("dev-entry", ""))]
    if not devs:
        sys.exit("no whole-disk device for " + img)
    print(devs[0])
' "$image"
}

do_attach() {
  local size_gb="${1:-}" mount_line mode data_parent scratch_dev mnt_dev data_dev
  case "$size_gb" in
    '' | *[!0-9]* | 0) fail "attach needs a positive integer size in GB, got '$size_gb'" ;;
  esac
  : "${GITHUB_ENV:?GITHUB_ENV is not set}"

  scratch="$(mktemp -d /private/var/tmp/rustain-vol.XXXXXX)"
  # Exported at once so the detach step can clean up after any later failure.
  echo "RUSTAIN_VOL_SCRATCH=$scratch" >> "$GITHUB_ENV"
  image="$scratch/vol.dmg"
  mnt="$scratch/mnt"
  scratch_ok || fail "scratch $scratch is not canonical, owner-private and non-symlink"
  mkdir -m 700 "$mnt"

  # -uid/-gid/-mode make the image root writable by, and only by, this user.
  hdiutil create -size "${size_gb}g" -fs APFS -volname "RustainVol" -layout GPTSPUD \
    -uid "$(id -u)" -gid "$(id -g)" -mode 700 "$image"
  [[ -f "$image" && -O "$image" ]] || fail "$image is not a runner-owned file"

  # Attached exactly once.
  hdiutil attach "$image" -nobrowse -noautoopen -owners on -mountpoint "$mnt"
  [[ "$(attach_state)" == attached ]] || fail "image not attached solely at $mnt"

  # Exactly one mount at $mnt, APFS, ownership enforced, root owned by us.
  mount_line="$(mount | grep -F " on $mnt (")"
  test "$(printf '%s\n' "$mount_line" | wc -l | tr -d ' ')" = "1"
  case "$mount_line" in *"(apfs,"*) ;; *) fail "not APFS: $mount_line" ;; esac
  case "$mount_line" in *noowners*) fail "ownership not enforced: $mount_line" ;; esac
  echo "$mount_line"
  # Mounted volume roots can come up 0755 and the proof needs a runner-private root; the two checks below still decide.
  chmod 700 "$mnt" 2>/dev/null || true
  stat -f 'path=%N type=%Sp owner=%Su:%Sg mode=%Lp' "$mnt"
  echo "runner uid=$(id -u) gid=$(id -g) canonical=$(cd "$mnt" && pwd -P)"
  mode="$(stat -f %Lp "$mnt")"
  [[ -O "$mnt" ]] || fail "$mnt is not owned by the runner user"
  [[ "$mode" == 700 ]] || fail "$mnt mode is $mode, expected 700"

  data_parent="$mnt/data-parent"
  mkdir -m 700 "$data_parent"
  data_parent="$(cd "$data_parent" && pwd -P)"
  mode="$(stat -f %Lp "$data_parent")"
  [[ -O "$data_parent" && ! -L "$data_parent" && "$mode" == 700 ]] || fail "$data_parent is not a runner-owned mode 700 directory"
  scratch_dev="$(stat -f %d "$scratch")"
  mnt_dev="$(stat -f %d "$mnt")"
  data_dev="$(stat -f %d "$data_parent")"
  [[ "$data_dev" == "$mnt_dev" && "$mnt_dev" != "$scratch_dev" ]] || fail "$data_parent is not on the dedicated volume"

  # Diagnostics only: nothing here changes state or decides the job. An extended
  # ACL on any ancestor makes the product refuse the path, so show them all.
  sw_vers || true
  mount || true
  echo "--- ancestors of $data_parent"
  ancestors "$data_parent"
  echo "--- ancestors of $HOME"
  ancestors "$HOME"
  xattr -l "$data_parent" || true
  for p in / /Users /Users/runner /System/Volumes/Data "$scratch" "$mnt" "$data_parent"; do
    stat -f '%N dev=%d fsid=%i type=%T mode=%Sp owner=%Su:%Sg flags=%Sf' "$p" || true
  done

  echo "RUSTAIN_VOL_DATA_PARENT=$data_parent" >> "$GITHUB_ENV"
}

do_detach() {
  local s mounts
  if [ -z "${RUSTAIN_VOL_SCRATCH:-}" ]; then
    echo "no dedicated volume was started; nothing to detach"
    return 0
  fi
  scratch="$RUSTAIN_VOL_SCRATCH"
  case "$scratch" in
    /private/var/tmp/rustain-vol.??????) ;;
    *) fail "unexpected scratch path $scratch; not touching it" ;;
  esac
  image="$scratch/vol.dmg"
  mnt="$scratch/mnt"
  [ -e "$scratch" ] || { echo "$scratch already removed"; return 0; }

  # No -force: a busy volume must fail the step, not be torn down. hdiutil unmounts the
  # volume first and can then answer "Resource busy" for the disk; a retry against the
  # mount point would then fail because the mount point is gone, so retry on the device.
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    dev="$(image_device)" || fail "cannot determine attachment; $scratch left in place"
    [ -n "$dev" ] || break
    hdiutil detach "$dev" || sleep 3
  done
  dev="$(image_device)" || fail "cannot verify detach; $scratch left in place"
  [ -z "$dev" ] || fail "$image still attached as $dev; $scratch left in place"
  mounts="$(mount)"
  case "$mounts" in *" on $mnt ("*) fail "$mnt still mounted; $scratch left in place" ;; esac
  scratch_ok || fail "$scratch is no longer canonical, owner-private and non-symlink; not removing"
  rm -f "$image" || fail "could not remove $image"
  # After detach $mnt is either gone or an empty directory.
  if [[ -e "$mnt" || -L "$mnt" ]]; then rmdir "$mnt" || fail "could not remove $mnt"; fi
  rmdir "$scratch" || fail "could not remove $scratch"
  echo "dedicated volume detached and removed"
}

scratch=""
image=""
mnt=""
case "${1:-}" in
  attach) shift; do_attach "$@" ;;
  detach) do_detach ;;
  ancestors) ancestors "${2:?ancestors needs a path}" ;;
  *) echo "usage: $0 attach <size-gb> | detach | ancestors <path>" >&2; exit 2 ;;
esac
