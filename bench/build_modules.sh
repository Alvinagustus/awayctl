#!/usr/bin/env bash
set -euo pipefail

# Builds the two modules the A/B compares, both from the same virtax release for
# the running kernel: one as released, one with patches/0001-*.patch applied.
# Usage: bench/build_modules.sh <work-dir>
# Leaves stock.ko, patched.ko, memory-test and modules.json (what they were built
# from) in <work-dir>, which the A/B takes as MODULES_DIR.
# Needs: git, cargo, zig 0.17.1 and the running kernel's headers.

export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="${1:?usage: build_modules.sh <work-dir>}"
VIRTAX_VERSION="${VIRTAX_VERSION:-v0.1.30}"
export VIRTAX_KERNEL_HEADERS="${VIRTAX_KERNEL_HEADERS:-/lib/modules/$(uname -r)/build}"

mkdir -p "$WORK"
WORK="$(cd "$WORK" && pwd)"
PATCH="$REPO_ROOT/patches/0001-tiered-eviction-and-away-stats.patch"

for name in stock patched; do
  tree="$WORK/virtax-$name"
  rm -rf "$tree"
  git clone -q --depth 1 --branch "$VIRTAX_VERSION" https://github.com/boxd-sh/virtax.git "$tree"
  if [[ "$name" == patched ]]; then
    git -C "$tree" apply "$PATCH"
  fi
  cd "$tree/worker/kernel"
  test_bin="$(cargo test --test memory --no-run --message-format=json | python3 -c 'import json,sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "memory" and m.get("executable"):
        print(m["executable"])' | tail -n 1)"
  module="$(find "$tree/target" -path '*/out/module/virtax_host.ko' | head -n 1)"
  cp "$module" "$WORK/$name.ko"
  [[ "$name" == stock ]] || cp "$test_bin" "$WORK/memory-test"
done

sha() { sha256sum "$1" | cut -d' ' -f1; }
cat > "$WORK/modules.json" <<JSON
{
  "virtax_version": "$VIRTAX_VERSION",
  "virtax_commit": "$(git -C "$WORK/virtax-stock" rev-parse HEAD)",
  "kernel_release": "$(uname -r)",
  "patch_sha256": "$(sha "$PATCH")",
  "stock_ko_sha256": "$(sha "$WORK/stock.ko")",
  "patched_ko_sha256": "$(sha "$WORK/patched.ko")"
}
JSON
cat "$WORK/modules.json"
