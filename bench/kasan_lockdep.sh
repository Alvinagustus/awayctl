#!/usr/bin/env bash
set -euo pipefail

# Boots the patched virtax_host.ko under KASAN + lockdep in QEMU+KVM and runs the
# patch's kernel tests in it. The whole serial console becomes the evidence log.
#
# Usage: bench/kasan_lockdep.sh <debug-kernel-dir> <virtax-tree>
#   <debug-kernel-dir>  what bench/build_debug_kernel.sh built
#   <virtax-tree>       virtax v0.1.30 with patches/0001-*.patch applied
# Needs: qemu-system-x86_64, /dev/kvm, cpio, mkfs.ext4, cargo and zig 0.17.1.

export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH:/usr/sbin:/sbin"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEBUG_DIR="$(cd "${1:?usage: kasan_lockdep.sh <debug-kernel-dir> <virtax-tree>}" && pwd)"
VIRTAX_TREE="$(cd "${2:?usage: kasan_lockdep.sh <debug-kernel-dir> <virtax-tree>}" && pwd)"
LOG_PATH="${LOG_PATH:-$REPO_ROOT/results/kasan_lockdep.log}"
ROOT_URL="https://dl-cdn.alpinelinux.org/alpine/v3.24/releases/x86_64/alpine-minirootfs-3.24.4-x86_64.tar.gz"
ROOT_SHA256="cdaa38cb8de3537967ee5b6c9b6cd00cc962da2b018e6eea48696bb274923012"

mapfile -t TESTS < "$REPO_ROOT/bench/kernel_tests.txt"

WORK="$(mktemp -d /var/tmp/awayctl-kasan.XXXXXX)"
trap 'rm -rf "$WORK"' EXIT

echo "[kasan] building virtax_host.ko and its tests against $DEBUG_DIR/linux"
# The module's build refuses stack frames over 1024 bytes. KASAN puts redzones around
# every variable on the stack (and doubles the kernel's stacks for it), which takes
# functions of virtax's own over that too, so this instrumented copy, and only it,
# is built with a larger limit. The module a host gets is built with the real one.
SOURCE="$DEBUG_DIR/virtax-kasan"
rm -rf "$SOURCE"
mkdir "$SOURCE"
tar -C "$VIRTAX_TREE" --exclude=./target --exclude=./.git -cf - . | tar -C "$SOURCE" -xf -
sed -i -E 's/(const MOST_FRAME: [a-z0-9]+ = )[0-9_]+;/\14096;/' "$SOURCE/worker/kernel/src/frames.rs"
grep -q 'const MOST_FRAME: .* = 4096;' "$SOURCE/worker/kernel/src/frames.rs"
cd "$SOURCE/worker/kernel"
export VIRTAX_KERNEL_HEADERS="$DEBUG_DIR/linux" CARGO_TARGET_DIR="$DEBUG_DIR/target"
cargo test --test memory --no-run --message-format=json > "$WORK/cargo.json"
TEST_BIN="$(python3 -c 'import json,sys
for line in open(sys.argv[1]):
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "memory" and m.get("executable"):
        print(m["executable"])' "$WORK/cargo.json" | tail -n 1)"
MODULE="$(find "$DEBUG_DIR/target" -path '*/out/module/virtax_host.ko' -printf '%T@ %p\n' | sort -n | tail -n 1 | cut -d' ' -f2-)"
[[ -x "$TEST_BIN" && -f "$MODULE" ]] || { echo "error: the module or its tests were not built" >&2; exit 1; }

if ! echo "$ROOT_SHA256  $DEBUG_DIR/alpine.tar.gz" | sha256sum --check --status 2>/dev/null; then
  curl -fsSL --retry 3 -o "$DEBUG_DIR/alpine.tar.gz" "$ROOT_URL"
  echo "$ROOT_SHA256  $DEBUG_DIR/alpine.tar.gz" | sha256sum --check --quiet
fi

ROOT="$WORK/root"
mkdir "$ROOT"
tar -xzf "$DEBUG_DIR/alpine.tar.gz" -C "$ROOT"
cp "$MODULE" "$ROOT/virtax_host.ko"
cp "$TEST_BIN" "$ROOT/memory-test"
printf '%s\n' "${TESTS[@]}" > "$ROOT/tests"
sha256sum "$MODULE" | cut -d' ' -f1 > "$ROOT/module.sha256"
{
  echo "asan $(nm -u "$MODULE" | grep -c ' __asan_')"
  echo "lockdep $(nm -u "$MODULE" | grep -cE ' (lock_acquire|lock_release|lockdep_|__lockdep|debug_check_no_locks|__might_(sleep|fault|resched))')"
} > "$ROOT/instrumented"
for library in $(ldd "$TEST_BIN" | grep -o '/[^ ]*'); do
  mkdir -p "$ROOT$(dirname "$library")"
  cp -L "$library" "$ROOT$library"
done

cat > "$ROOT/init" <<'INIT'
#!/bin/sh
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
mount -t tmpfs tmp /tmp
mkdir -p /disk /small
mount -t ext4 /dev/vda /disk
mount -t ext4 /dev/vdb /small
echo "awayctl-kasan: running $(uname -r)"
for option in KASAN KASAN_GENERIC KASAN_INLINE PROVE_LOCKING DEBUG_ATOMIC_SLEEP DEBUG_VM DEBUG_LIST DETECT_HUNG_TASK; do
    echo "awayctl-kasan: config $(zcat /proc/config.gz | grep "^CONFIG_$option=" || echo "CONFIG_$option is not set")"
done
echo "awayctl-kasan: module sha256 $(cat /module.sha256)"
while read -r kind count; do echo "awayctl-kasan: module uses $count $kind symbols"; done < /instrumented
insmod /virtax_host.ko && echo "awayctl-kasan: loaded $(grep ^virtax_host /proc/modules)"
if VIRTAX_TRY_DIR=/tmp VIRTAX_TRY_AWAY_DIR=/disk VIRTAX_TRY_FULL_DIR=/small \
    /memory-test --ignored --nocapture --test-threads 1 --exact $(cat /tests); then
    echo "awayctl-kasan: tests passed"
fi
rmmod virtax_host && echo "awayctl-kasan: unloaded"
echo "awayctl-kasan: lockdep still on: $(grep -c '^ debug_locks: *1' /proc/lockdep_stats)"
dmesg | grep -E 'BUG:|WARNING:|KASAN: |Oops|Call Trace|circular locking|inconsistent lock|invalid context|blocked for more than' > /tmp/bad
echo "awayctl-kasan: kernel error lines: $(wc -l < /tmp/bad)"
cat /tmp/bad
echo "awayctl-kasan: done"
poweroff -f
INIT
chmod 755 "$ROOT/init"
(cd "$ROOT" && find . | cpio --quiet -o -H newc | gzip -1) > "$WORK/initramfs.gz"

truncate -s 4G "$WORK/disk.img"
truncate -s 1536M "$WORK/small.img" # see bench/kernel_tests.sh
mkfs.ext4 -q -F "$WORK/disk.img"
mkfs.ext4 -q -F -m0 "$WORK/small.img"

as_root=()
[[ -w /dev/kvm ]] || as_root=(sudo)
timeout 600 "${as_root[@]}" qemu-system-x86_64 -enable-kvm -cpu host -smp 4 -m 3072 -nic none \
  -nographic -no-reboot -kernel "$DEBUG_DIR/bzImage" -initrd "$WORK/initramfs.gz" \
  -drive "file=$WORK/disk.img,if=virtio,format=raw,cache=none,aio=native" \
  -drive "file=$WORK/small.img,if=virtio,format=raw,cache=none,aio=native" \
  -append "console=ttyS0 rdinit=/init panic=-1" < /dev/null | tee "$WORK/console.log"

# The firmware's terminal escapes go; everything the kernel and the tests printed stays.
mkdir -p "$(dirname "$LOG_PATH")"
sed -e 's/\x1b\[[0-9;?]*[A-Za-z]//g' -e 's/\x1bc//g' -e 's/\r$//' -e 's/[[:space:]]*$//' "$WORK/console.log" > "$LOG_PATH"
echo "[kasan] wrote $LOG_PATH"

for want in 'config CONFIG_KASAN=y' 'config CONFIG_PROVE_LOCKING=y' 'tests passed' 'unloaded' \
  'lockdep still on: 1' 'kernel error lines: 0' 'done'; do
  grep -q "^awayctl-kasan: $want\$" "$LOG_PATH" || { echo "error: the log has no '$want'" >&2; exit 1; }
done
echo "[kasan] PASS"
