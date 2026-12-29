# `virtax_host.ko` Kernel Patch: Tiered Eviction & Away Telemetry

This directory contains the reproducible patch against `boxd-sh/virtax` tag `v0.1.25` (`worker/kernel/`):

- `0001-tiered-eviction-and-away-stats.patch`

## What It Adds (Strict ABI v2 Compatible)

- Preserves `VIRTAX_ABI = 2` so stock `virtax-worker` and `virtax-storage` binaries run unmodified.
- Additive ioctl `REGION_PRIORITY = 17` (`0xC050_7811`, 80 B) to set or query per-region eviction priority (`0 = BULK`, `1 = NORMAL`, `2 = HIGH`, `3 = PINNED`, `0xFFFF_FFFF = QUERY`).
- Additive ioctl `AWAY_STATS = 18` (`0xC068_7812`, 104 B) returning live `keep_bytes`, memory/away/room byte counts, lock-free monotonic atomic counters (`pages_evicted`, `pages_brought_in`, `bring_faults`, `evict_skips_pinned`, `evict_passes_bulk`, `evict_passes_normal`, `evict_passes_high`), region counts, and `features = 3`.
- CoW inheritance: `effectivePriority(layer)` computes the max priority across all sharing regions under `kernel.lock`. Unattached layers (`count == 0`) default to `BULK`; widely shared layers (`count > most_sharing`) are treated as non-evictable `PINNED`.
- Soft-ceiling `.all_pinned` handling across `makeRoom()`, `virtax_away_work()`, and `roomWithin(need, bound_ms)` to prevent deadlock and 2000ms stalls when pinned memory exceeds `keep`.
- 7 integration tests added to `worker/kernel/tests/memory/away.rs`.

## Build Prerequisites

- Linux kernel headers for the target host (e.g. `/usr/src/linux-headers-6.18.0-boxd6`).
- Exact `zig 0.17.1` (`x86_64-linux`) on `PATH` (enforced by `worker/kernel/build.rs`).
- Rust toolchain matching `virtax` workspace (`rust-toolchain`).

## Apply & Build

```bash
git clone https://github.com/boxd-sh/virtax.git virtax-src
cd virtax-src
git checkout -b feat/tiered-eviction-away-stats v0.1.25
git apply --check /path/to/awayctl/patches/0001-tiered-eviction-and-away-stats.patch
git apply /path/to/awayctl/patches/0001-tiered-eviction-and-away-stats.patch

cd worker/kernel
VIRTAX_KERNEL_HEADERS=/usr/src/linux-headers-$(uname -r) cargo build --lib
VIRTAX_KERNEL_HEADERS=/usr/src/linux-headers-$(uname -r) cargo test --lib
VIRTAX_KERNEL_HEADERS=/usr/src/linux-headers-$(uname -r) cargo test --tests --no-run
```

The built module is written under `target/debug/build/virtax-host-module/*/out/module/virtax_host.ko`. `build.rs` automatically verifies Zig-to-C signatures (`externs.rs`) and kernel stack-frame budgets (`frames.rs`).

## Safe Live Swap & Verification

Always drain and verify zero active regions and zero put-away pages before unloading `virtax_host`:

```bash
# Record stock module path for rollback
STOCK_KO=$(modinfo -n virtax_host)
PATCHED_KO=$(ls -1t target/debug/build/virtax-host-module/*/out/module/virtax_host.ko | head -n 1)

sudo awayctl audit --drain-check
sudo systemctl stop virtax-worker.service
sudo rmmod virtax_host
sudo insmod "$PATCHED_KO"

# Optional: run the 7 kernel integration tests (as root, using a disk-backed dir, not tmpfs)
TEST_BIN=$(cargo test --test memory --no-run --message-format=json | python3 -c 'import json,sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "memory" and m.get("executable"):
        print(m["executable"])' | tail -n 1)
sudo mkdir -p /var/tmp/virtax-test-away
sudo env VIRTAX_TRY_AWAY_DIR=/var/tmp/virtax-test-away "$TEST_BIN" --ignored --test-threads=1 \
  bulk_evicts_before_normal_and_high \
  pinned_region_never_evicts \
  cow_shared_layer_inherits_max_priority \
  all_pinned_exceeding_keep_does_not_deadlock \
  away_stats_matches_live_keep_and_thrash_counters \
  region_priority_invalid_args_rejected \
  bulk_eviction_batches_contiguous_runs_under_pinned_soft_ceiling
sudo rm -rf /var/tmp/virtax-test-away

sudo systemctl start virtax-worker.service
sudo awayctl status --json
```

## Rollback to Stock Module

```bash
sudo awayctl audit --drain-check
sudo systemctl stop virtax-worker.service
sudo rmmod virtax_host
sudo insmod "$STOCK_KO"
sudo systemctl start virtax-worker.service
```
