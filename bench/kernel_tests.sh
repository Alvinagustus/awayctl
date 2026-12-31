#!/usr/bin/env bash
set -euo pipefail

# Runs the kernel tests of bench/kernel_tests.txt against the virtax_host.ko that
# is loaded now, on a host with no machine running. Exits non-zero if any fails.
# Usage: bench/kernel_tests.sh <memory-test-binary> [test ...]
# WORK_DIR has to be on a disk: put_away refuses a file on tmpfs.

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TEST_BIN="$(realpath "${1:?usage: kernel_tests.sh <memory-test-binary> [test ...]}")"
shift
TESTS=("$@")
if [[ ${#TESTS[@]} -eq 0 ]]; then
  mapfile -t TESTS < "$REPO_ROOT/bench/kernel_tests.txt"
fi

WORK="$(mktemp -d "${WORK_DIR:-/var/tmp}/awayctl-tests.XXXXXX")"
cleanup() {
  sudo umount "$WORK/small" 2>/dev/null || true
  sudo rm -rf --one-file-system "$WORK"
}
trap cleanup EXIT

# A small file system of its own for the test that fills one.
mkdir "$WORK/away" "$WORK/small"
truncate -s 512M "$WORK/small.img"
/usr/sbin/mkfs.ext4 -q -F -m0 "$WORK/small.img"
sudo mount -o loop "$WORK/small.img" "$WORK/small"

sudo env VIRTAX_TRY_AWAY_DIR="$WORK/away" VIRTAX_TRY_FULL_DIR="$WORK/small" \
  "$TEST_BIN" --ignored --nocapture --test-threads=1 --exact "${TESTS[@]}"
