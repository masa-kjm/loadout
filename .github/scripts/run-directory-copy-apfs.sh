#!/usr/bin/env bash
set -euo pipefail

fixture_root="$(mktemp -d "${1:?provide a disposable fixture parent}/directory-copy-apfs.XXXXXX")"
fixture_root="$(cd "$fixture_root" && pwd -P)"
failed=0
mounts=()

# shellcheck disable=SC2329
cleanup() {
  local result="$?"
  local mountpoint
  local cleanup_failed=0
  for mountpoint in "${mounts[@]+"${mounts[@]}"}"; do
    if ! hdiutil detach "$mountpoint"; then
      echo "Could not detach the disposable APFS mount at $mountpoint" >&2
      cleanup_failed=1
    fi
  done
  if [ "$cleanup_failed" -eq 0 ]; then
    rm -rf -- "$fixture_root"
  else
    exit 1
  fi
  exit "$result"
}

trap cleanup EXIT

if [ -z "${LOADOUT_DIRECTORY_COPY_CUTOVER_BIN:-}" ]; then
  LOADOUT_DIRECTORY_COPY_CUTOVER_BIN="$(python3 .github/scripts/build-directory-copy-candidate.py "$fixture_root/candidate")"
fi
export LOADOUT_DIRECTORY_COPY_CUTOVER_BIN

record_filesystem() {
  local device
  device="$(df -P "$1" | awk 'NR == 2 { print $1 }')"
  mount | awk -v device="$device" '
    $1 == device { print; found=1 }
    END { exit !found }
  ' || return
  diskutil info "$device"
  diskutil info "$device" | awk -F: '
    /Type \(Bundle\)/ { gsub(/[[:space:]]/, "", $2); fs = tolower($2) }
    END { exit (fs != "apfs") }
  '
}

run_probe() {
  local log="$fixture_root/probe.log"
  local expected="$1"
  shift
  printf '\nCommand:'
  printf ' %q' "$@"
  printf '\n'
  if ! "$@" 2>&1 | tee "$log"; then
    failed=1
  elif ! grep -Eq "^test result: ok\. $expected passed; 0 failed;" "$log"; then
    echo "Expected exactly $expected passing native tests." >&2
    failed=1
  fi
}

record_mount_options() {
  mount | awk -v path="$1" '
    index($0, " on " path " (") { print; found=1 }
    END { exit !found }
  '
}

ensure_nodev() {
  local mountpoint="$1"
  local options
  options="$(record_mount_options "$mountpoint")" || return
  if [[ "$options" != *,\ nodev,* && "$options" != *,\ nodev\) ]]; then
    sudo mount -u -o nodev "$mountpoint" || return
    options="$(record_mount_options "$mountpoint")" || return
  fi
  printf '%s\n' "$options"
  [[ "$options" == *,\ nodev,* || "$options" == *,\ nodev\) ]]
}

sw_vers
uname -m
rustc -Vv
cargo -V
echo "Host fixture root: $fixture_root"
record_filesystem "$fixture_root"

for sensitivity in false true; do
  filesystem="APFS"
  if [ "$sensitivity" = true ]; then
    filesystem="Case-sensitive APFS"
  fi
  image="$fixture_root/apfs-$sensitivity.sparseimage"
  mountpoint="$fixture_root/mount-$sensitivity"
  mkdir "$mountpoint"
  if hdiutil create -quiet -size 512m -type SPARSE -fs "$filesystem" \
    -uid "$(id -u)" -gid "$(id -g)" -mode 0755 -volname "Loadout-$sensitivity" "$image" \
    && hdiutil attach -nobrowse -owners on -mountpoint "$mountpoint" "$image"; then
    mounts+=("$mountpoint")
    echo "Image fixture root: $mountpoint"
    if record_filesystem "$mountpoint" && ensure_nodev "$mountpoint"; then
      run_probe 7 env TMPDIR="$mountpoint" LOADOUT_APFS_EXPECT_CASE_SENSITIVE="$sensitivity" \
        cargo test --locked --lib native_directory_copy_apfs_ -- \
        --ignored --nocapture --skip native_directory_copy_apfs_cross_mount
      run_probe 4 env TMPDIR="$mountpoint" cargo test --locked --lib \
        inspection::directory_copy::tests::native_directory_copy -- --ignored --nocapture
      run_probe 6 env TMPDIR="$mountpoint" cargo test --locked --lib \
        executor::file_copy::association_tests -- --ignored --nocapture
      run_probe 1 env TMPDIR="$fixture_root" LOADOUT_APFS_FOREIGN_MOUNT="$mountpoint" \
        cargo test --locked --lib native_directory_copy_apfs_cross_mount -- --ignored --nocapture
      run_probe 9 env TMPDIR="$mountpoint" cargo test --locked --test cli_directory_copy -- \
        --include-ignored --nocapture
      run_probe 8 env TMPDIR="$mountpoint" cargo test --locked --test cli_adopt_files -- \
        --include-ignored --nocapture
      run_probe 5 env TMPDIR="$mountpoint" cargo test --locked --lib cli::adoption::tests -- \
        --include-ignored --nocapture
    else
      echo "Could not establish disposable nodev APFS fixture with case_sensitive=$sensitivity." >&2
      failed=1
    fi
  else
    echo "APFS image fixture with case_sensitive=$sensitivity was unavailable." >&2
    failed=1
  fi
done

echo "Same-device Darwin mount substitution was not exercised by these fixtures."
exit "$failed"
