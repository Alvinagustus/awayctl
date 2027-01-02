# `virtax_host.ko` Kernel Patch: Tiered Eviction & Away Telemetry

This directory contains the reproducible patch against `boxd-sh/virtax` tag `v0.1.30` (`worker/kernel/`):

- `0001-tiered-eviction-and-away-stats.patch`

## What It Adds (Strict ABI v2 Compatible)

- Preserves `VIRTAX_ABI = 2` so stock `virtax-worker` and `virtax-storage` binaries run unmodified.
- Additive ioctl `REGION_PRIORITY = 17` (`0xC050_7811`, 80 B) to set or query per-region eviction priority (`0 = BULK`, `1 = NORMAL`, `2 = HIGH`, `3 = PINNED`, `0xFFFF_FFFF = QUERY`).
- Additive ioctl `AWAY_STATS = 18` (`0xC068_7812`, 104 B) returning live `keep_bytes`, memory/away/room byte counts, lock-free monotonic atomic counters (`pages_evicted`, `pages_brought_in`, `bring_faults`, `evict_skips_pinned`, `evict_passes_bulk`, `evict_passes_normal`, `evict_passes_high`), region counts, and `features = 3`.
- CoW inheritance: `rankLayers()` gives each layer the max priority of the regions that share it, in one walk under `kernel.lock`. A layer under no region counts as `BULK`; one under more than `most_sharing` (256) regions counts as `PINNED`.
- Soft-ceiling `.all_pinned` handling across `makeRoom()`, `virtax_away_work()`, and `roomWithin(need, bound_ms)` to prevent deadlock and 2000 ms stalls when pinned memory exceeds `keep`. A failed write to the put-away file is not taken for "all pinned": `keep` holds, as on the stock module.
- 9 integration tests added to `worker/kernel/tests/memory/away.rs`.

## Build Prerequisites

- Linux kernel headers for the target host (e.g. `/usr/src/linux-headers-6.18.0-boxd6`).
- Exact `zig 0.17.1` (`x86_64-linux`) on `PATH` (enforced by `worker/kernel/build.rs`).
- Rust toolchain matching `virtax` workspace (`rust-toolchain`).

## Apply & Build

```bash
git clone https://github.com/boxd-sh/virtax.git virtax-src
cd virtax-src
git checkout -b feat/tiered-eviction-away-stats v0.1.30
git apply --check /path/to/awayctl/patches/0001-tiered-eviction-and-away-stats.patch
git apply /path/to/awayctl/patches/0001-tiered-eviction-and-away-stats.patch

cd worker/kernel
VIRTAX_KERNEL_HEADERS=/usr/src/linux-headers-$(uname -r) cargo build --lib
VIRTAX_KERNEL_HEADERS=/usr/src/linux-headers-$(uname -r) cargo test --lib
VIRTAX_KERNEL_HEADERS=/usr/src/linux-headers-$(uname -r) cargo test --tests --no-run
```

The built module is written under the workspace's `../../target/debug/build/virtax-host-module/*/out/module/virtax_host.ko`. `build.rs` automatically verifies Zig-to-C signatures (`externs.rs`) and kernel stack-frame budgets (`frames.rs`).

## Safe Live Swap & Verification

Always drain and verify zero active regions and zero put-away pages before unloading `virtax_host`:

```bash
# In worker/kernel. Record stock module path for rollback
STOCK_KO=$(modinfo -n virtax_host)
PATCHED_KO=$(realpath "$(ls -1t ../../target/debug/build/virtax-host-module/*/out/module/virtax_host.ko | head -n 1)")
[ -f "$PATCHED_KO" ] || echo "stop here: the module was not built"

sudo awayctl audit --drain-check
sudo systemctl stop virtax-worker.service virtax-storage.service
sudo rmmod virtax_host
sudo insmod "$PATCHED_KO"

# Optional: run the 9 kernel integration tests (WORK_DIR, /var/tmp by default, has to be on a disk, not tmpfs)
TEST_BIN=$(cargo test --test memory --no-run --message-format=json | python3 -c 'import json,sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "memory" and m.get("executable"):
        print(m["executable"])' | tail -n 1)
bash /path/to/awayctl/bench/kernel_tests.sh "$TEST_BIN"

sudo systemctl start virtax-storage.service virtax-worker.service
sudo awayctl status --json
```

## Rollback to Stock Module

```bash
sudo awayctl audit --drain-check
sudo systemctl stop virtax-worker.service virtax-storage.service
sudo rmmod virtax_host
sudo insmod "$STOCK_KO"
sudo systemctl start virtax-storage.service virtax-worker.service
```

## License

The patch changes files of [Virtax](https://github.com/boxd-sh/virtax), which stay under Virtax's own licenses, and the changes to them are offered under the same:

| Patched files in `worker/kernel/` | License |
| :--- | :--- |
| `zig/Away.zig`, `zig/Layer.zig`, `zig/Region.zig`, `zig/control.zig` | GPL-2.0-only |
| `zig/abi.zig` | GPL-2.0-only OR MIT |
| `src/*.rs`, `tests/memory/away.rs` | PolyForm Noncommercial 1.0.0 with the Virtax Small Company Exception |

Virtax's [LICENSE](https://github.com/boxd-sh/virtax/blob/v0.1.30/LICENSE) and [REUSE.toml](https://github.com/boxd-sh/virtax/blob/v0.1.30/REUSE.toml) are what applies.
