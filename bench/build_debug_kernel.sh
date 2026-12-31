#!/usr/bin/env bash
set -euo pipefail

# Builds the KASAN + lockdep debug kernel that bench/kasan_lockdep.sh boots.
# Usage: bench/build_debug_kernel.sh <work-dir>
# Leaves the configured tree in <work-dir>/linux and the image in <work-dir>/bzImage.
# Needs: gcc, make, flex, bison, bc, libelf-dev, libssl-dev, curl, xz-utils (about 8 GiB of disk).

KERNEL_VERSION="${KERNEL_VERSION:-6.18}"
WORK="${1:?usage: build_debug_kernel.sh <work-dir>}"
BASE_URL="https://cdn.kernel.org/pub/linux/kernel/v6.x"
ARCHIVE="linux-$KERNEL_VERSION.tar.xz"

mkdir -p "$WORK"
WORK="$(cd "$WORK" && pwd)"
cd "$WORK"

if [[ ! -d linux ]]; then
  curl -fsSL --retry 3 -o "$ARCHIVE" "$BASE_URL/$ARCHIVE"
  curl -fsSL --retry 3 "$BASE_URL/sha256sums.asc" | grep " $ARCHIVE\$" | sha256sum --check --quiet
  mkdir linux.part
  tar -xf "$ARCHIVE" -C linux.part --strip-components=1
  mv linux.part linux
  rm -f "$ARCHIVE"
fi

cd linux
make -s x86_64_defconfig kvm_guest.config
# virtax_host needs MAPPING_DIRTY_HELPERS, which has no prompt: vmwgfx selects it.
scripts/config --set-str LOCALVERSION "-boxd-debug" --disable LOCALVERSION_AUTO \
  --enable KASAN --enable KASAN_GENERIC --enable KASAN_INLINE \
  --enable PROVE_LOCKING --enable DEBUG_ATOMIC_SLEEP --enable DEBUG_VM --enable DEBUG_LIST \
  --enable DETECT_HUNG_TASK --enable IKCONFIG --enable IKCONFIG_PROC \
  --enable MODULES --enable MODULE_UNLOAD --enable EXT4_FS --enable VIRTIO_BLK --enable BLK_DEV_LOOP \
  --module DRM --module DRM_VMWGFX --disable DRM_I915 --disable WERROR --disable DEBUG_INFO_BTF \
  --disable SOUND --disable WIRELESS --disable WLAN --disable USB_SUPPORT --disable NFS_FS
make -s olddefconfig
for want in KASAN KASAN_GENERIC KASAN_INLINE PROVE_LOCKING DEBUG_ATOMIC_SLEEP DEBUG_VM DEBUG_LIST MAPPING_DIRTY_HELPERS; do
  grep -q "^CONFIG_$want=y" .config || { echo "error: CONFIG_$want did not stay enabled" >&2; exit 1; }
done
make -s -j"$(nproc)" bzImage modules_prepare
[[ -f vmlinux.symvers ]] && cp vmlinux.symvers Module.symvers
cp arch/x86/boot/bzImage "$WORK/bzImage"
echo "built $(cat include/config/kernel.release) -> $WORK/bzImage"
