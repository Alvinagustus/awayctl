#!/usr/bin/env bash
set -euo pipefail

# Runs the kernel tests of bench/kernel_tests.txt against the virtax_host.ko that
# is loaded now, on a host with no machine running. Exits non-zero if any fails.
# Usage: bench/kernel_tests.sh <memory-test-binary> [test ...]
# WORK_DIR has to be on a disk: put_away refuses a file on tmpfs.
# Load the module anew first, or run `awayctl keep --disable`: a put_away the worker
# left on makes the first test fail, because it ends with put_away off.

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

# A small file system of its own for the test that fills one. It has to have room for
# the whole of that test's 1 GiB put-away file once the test makes room again: a page
# brought back leaves its blocks in the file, so on a smaller one the disk can fill
# for good, and the machine then waits for room that never comes.
mkdir "$WORK/away" "$WORK/small"
truncate -s 1536M "$WORK/small.img"
/usr/sbin/mkfs.ext4 -q -F -m0 "$WORK/small.img"
sudo mount -o loop "$WORK/small.img" "$WORK/small"

sudo env VIRTAX_TRY_AWAY_DIR="$WORK/away" VIRTAX_TRY_FULL_DIR="$WORK/small" \
  "$TEST_BIN" --ignored --nocapture --test-threads=1 --exact "${TESTS[@]}"
