# awayctl

A small Rust CLI for managing Virtax's `put_away` memory overcommit live on a running host, without restarting the worker or interrupting microVMs.

Built for the [virtax holiday hackathon](https://virtax.dev/hackathon/). Talks directly to Virtax's stock `/dev/virtax-control` device (host module ABI 2+), with no kernel patches or extra services required.

## What Problem Does This Solve?

Virtax lets a host run more microVMs than its physical RAM by moving cold memory pages out to a local SSD file (`put_away`). It works well, but operating it day to day leaves three gaps:

1. **You cannot change the RAM limit (`keep`) live.** Changing how much RAM microVMs may hold before paging to SSD normally means editing `cluster.toml` and restarting `virtax-worker`, which drains the host.
2. **You only see host-wide totals.** `vx node get` shows total memory put away and remaining swap room, not which microVMs are using RAM vs SSD, or how much memory is shared across frozen `Point` snapshots versus unique to one VM.
3. **Upgrades can stall without telling you why.** `virtax-install up` will not swap `virtax_host.ko` if any swapped pages or leftover regions are still held, and there is no quick pre-flight check to list what is blocking the drain.

`awayctl` fixes all three from one binary:

- **Change `keep` on the fly (`awayctl keep 256MiB`)**: Updates the host RAM ceiling in microseconds with zero worker drain and zero VM restarts.
- **See per-VM and shared snapshot memory (`status`, `top`, `layers`)**: Maps kernel regions back to `mch_*` microVMs and shared `Point` layers without double-counting shared pages.
- **Check before draining (`audit --drain-check`)**: Lists active swap holders, unmapped orphan regions, and deep layer chains. Exits with code `2` if anything blocks a drain, or `0` when the host is clear.
- **Auto-tune under pressure (`watch`)**: Watches Linux memory pressure (PSI) and remaining swap room, adjusting `keep` within your min/max limits and cooldown window.

### Live Test Summary (Virtax `0.1.21`, Linux `6.18.0-boxd6`)

| What was tested | Measured result |
| :--- | :--- |
| Live `keep` update (uncontended) | **9 us** (`6 us` when relaxing; `2.64 ms` during heavy writeback) |
| Disruption to running microVMs | **0** restarts, **0** `-EBUSY` errors, all 6 VMM PIDs unchanged |
| Shared vs unique memory accounting | **0 B** difference against kernel totals across **2.56 GiB** |
| Offline unit tests | **37/37** passing via `MockControl` |

## Quick Start

### Requirements

- A Linux Virtax worker with `/dev/virtax-control` and `/sys/module/virtax_host/parameters/abi >= 2`
- `sudo` / root access (required by `/dev/virtax-control`)
- Rust toolchain (edition 2021)

### Build and Test

```bash
cargo build --release
cargo test --workspace
```

All 37 unit tests run offline using `MockControl` (no live Virtax host needed). They cover ABI struct sizes, ioctl constants, the ban on `WRITTEN(6)`, region pagination deduplication, `-ENOSPC` buffer resizing, CoW math, `--disable` argument checks, exit codes, and the `watch` hysteresis loop.

### Usage Examples

Every subcommand supports `--json` if you want to script around it.

```bash
# Node summary: RAM, swapped memory, swap room, worker.toml config, and host PSI
sudo ./target/release/awayctl status

# Per-VM breakdown: RAM, SSD swap, unique bytes, and shared snapshot bytes
sudo ./target/release/awayctl top --sort total

# Inspect shared Point layers and physical page runs
sudo ./target/release/awayctl layers --shared-only

# Pre-upgrade check (exit 0 = safe to drain, exit 2 = blockers found)
sudo ./target/release/awayctl audit --drain-check --warn-layers 8

# Change the live RAM ceiling without restarting the worker
sudo ./target/release/awayctl keep 256MiB
sudo ./target/release/awayctl keep 4GiB --json

# Run automatic PSI + swap-room control (dry-run first)
sudo ./target/release/awayctl watch \
  --min-keep 256MiB --max-keep 4GiB --initial-keep 768MiB \
  --step 128MiB --psi-high 5.0 --psi-low 0.5 \
  --min-room 256MiB --cooldown 2 --interval 1 --dry-run --json
```

### Commands

| Command | What it does |
| :--- | :--- |
| `status` | Shows node-wide `HELD(12)` totals (`in_memory`, `put_away`, `room`, `layers`, `regions`), active `worker.toml` settings, and `/proc/pressure/memory` PSI. |
| `top` | Lists each running VM/region with RAM (`held`), SSD (`away`), unique bytes, shared CoW bytes, and proportional share reconciled against `HELD(12)`. |
| `layers` | Lists each distinct memory layer queried via `HOLDS(8)`, its physical page runs, how many regions share it (`refcount`), and whether it is `shared` or `unique`. |
| `audit` | Checks for active swap holders, global `put_away > 0`, unmapped orphan regions, and deep layer chains. With `--drain-check`, returns exit code `2` when blocked and `0` when ready. |
| `keep <size>` | Atomically updates the live `keep` limit using the exact backing-file path from `/etc/virtax/worker.toml`. Use `--disable` (mutually exclusive with `<size>` and `--backing-file`) to explicitly pass an empty path. |
| `watch` | Runs a bounded control loop reading host PSI and swap room, stepping `keep` up or down with deadband thresholds, cooldown, `--log-file`, and `--dry-run`. |

## How It Works Under the Hood

`awayctl` is split into two crates:

```text
.
├── Cargo.toml
├── crates/
│   ├── awayctl-sys/    # Safe Rust wrappers for virtax_host.ko ABI 2 ioctls + MockControl
│   └── awayctl/        # CLI, CoW attribution engine, drain audit, and watch loop
└── bench/
    └── prove.sh        # Live 3-proof benchmark script (writes results/proof.json)
```

### 1. Talking Directly to `virtax_host.ko` (ABI 2)

`awayctl-sys` uses the existing ioctls exposed by Virtax's stock `virtax_host.ko` module. Every `#[repr(C)]` struct has compile-time `size_of` checks verified against `/usr/src/virtax-host-0.1.21/host.c`.

The destructive dirty-tracking ioctl `WRITTEN(6)` (`0x7806`) is never defined or called anywhere in the codebase (enforced by a unit test) so `awayctl` can never interfere with live migration.

| ioctl | Code | Struct Size | Units | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `HOLDS(8)` | `0xC060_7808` | 96 B (`AbiHolds`), 16 B (`AbiPages`) | bytes | Physical page runs held by a named memory layer |
| `PUT_AWAY(11)` | `0xD020_780B` | 4128 B (`AbiPutAway`) | bytes | Set backing-file path and live `keep` limit |
| `HELD(12)` | `0xC028_780C` | 40 B (`AbiHeld`) | bytes | Host-wide `in_memory`, `put_away`, `room`, layer/region counts |
| `REGIONS(16)` | `0xC028_7810` | 40 B (`AbiRegions`), 224 B (`AbiListed`) | `size`: B; `held`/`away`: 4 KiB pages | Paginated list of active kernel regions |

### 2. Why `keep` Needs Zero Drain

In Virtax's host module (`Away.zig`), calling `PUT_AWAY(11)` with the **exact same backing-file path** that is already active skips the reopen/busy checks and runs `@atomicStore` on `keep` followed by `kernel.away.kick()`.

Because there is no getter ioctl for the active path, `awayctl` reads `[own.put_away].file` directly from `/etc/virtax/worker.toml` by default so it never guesses the path or accidentally triggers a file reopen.

### 3. Separating Shared vs Private Snapshot Memory

If two microVMs are forked from the same `Point`, simply summing per-VM memory double-counts the shared base layer. `awayctl` avoids this by:

1. Paginating `REGIONS(16)` (256 entries per call) and deduplicating by region name.
2. Joining each region against `/var/lib/virtax/worker/held.json` (`own` plus its `under[]` ancestor chain).
3. Querying `HOLDS(8)` once per unique layer name. If a layer has more physical runs than the buffer fits (`-ENOSPC`), `awayctl-sys` grows the buffer 4x per retry (from 4,096 up to 1,048,576 runs).
4. Marking layers with `refcount > 1` as `shared` and checking the deduplicated total against `HELD(12)`.

## Live Benchmark Results

Tested on a single Virtax `0.1.21` host (`full-fern`, Linux `6.18.0-boxd6`, 4 vCPU, 16 GiB RAM, 4 GiB SSD `put_away` file):

| Proof | Result | What happened |
| :--- | :--- | :--- |
| **1. Zero-drain `keep`** | PASS | `9 us` (`4 GiB -> 256 MiB`), `2.64 ms` (`128 MiB` during active eviction), `6 us` (`4 GiB` relax); 0 VM restarts, 0 `-EBUSY`, all 6 VMM PIDs unchanged, heartbeats kept ticking |
| **2. CoW attribution & drain audit** | PASS | `665.12 MiB` shared frozen Point layer (`refcount: 2`) + `1.91 GiB` unique = `2.56 GiB` (**0 B** difference vs `HELD(12)`); `audit --drain-check` exited `2` (6 blockers), then `0` after cleanup |
| **3. `watch` hysteresis loop** | PASS | Ran 10 s from `--initial-keep 768MiB`: 5 live `relax` steps (`768 -> 1408 MiB`, `6-15 us` each) + 5 `cooldown` skips (2 s cooldown respected) |

<details>
<summary>Raw numbers from <code>bench/prove.sh</code></summary>

- **MicroVMs**: `prove-hot-1` (`mch_50e5577a92e2843e8824`), `prove-hot-2` (`mch_49efed65ae1d1632265c`), `prove-cold-1` (`mch_f56875a210a400c09506`), `prove-cold-2` (`mch_f09fc6ae6a5f2202afb8`), `prove-sib-1` (`mch_628c2582b77ad8de930f`).
- **Proof 1**: VMM PIDs stayed identical (`13088`, `13550`, `13591`, `13632`, `13672`, `4763`). Heartbeats advanced `prove-hot-1: 5 -> 14` and `prove-hot-2: 1 -> 9`. Swapped memory (`put_away`) moved `0 B -> 1.40 GiB -> 1.92 GiB -> 1.90 GiB`. Ioctl latencies: `[9, 2643, 6]` us (median `9 us`).
- **Proof 2**: Point `pnt_ace419ddb734c3d20589`. Shared layer `mch_f56875a210a400c09506.18f4c8884db33b80` held `697,425,920 B` across `region-26` and `region-28`. Unique bytes = `2,047,352,832 B`. Kernel `in_memory + put_away` = `253,468,672 + 2,491,310,080 = 2,744,778,752 B` (`0 B` delta across 6 layers and 5 regions).
- **Proof 3**: `psi_full_avg10 = 0.00 <= 0.50`; `relax` progression `768 -> 896 -> 1024 -> 1152 -> 1280 -> 1408 MiB` with ioctl times `[7, 6, 15, 8, 7]` us.

</details>

To re-run the live proof suite yourself (needs `vx`, a running `virtax-worker`, and `VIRTAX_API_KEY`):

```bash
bash bench/prove.sh
```

The script spins up temporary Alpine microVMs and a Point, runs all three proofs, writes `results/proof.json`, restores `keep` to `4GiB`, cleans up all temporary VMs and disks, and confirms `audit --drain-check` exits `0`.

## What Was Built During the Hackathon

Everything in this repository was written from scratch for the virtax holiday hackathon:

- `crates/awayctl-sys`: Rust ABI 2 ioctl client (`HOLDS`, `PUT_AWAY`, `HELD`, `REGIONS`), layout checks, `-ENOSPC` retry growth, region pagination deduplication, and `MockControl`.
- `crates/awayctl`: CLI, `held.json` CoW attribution and reconciliation engine, drain-blocker audit, and `watch` hysteresis controller.
- `bench/prove.sh`: End-to-end live verification harness and cleanup check.

Unlike read-only telemetry tools, `awayctl` focuses on active zero-drain control (`PUT_AWAY(11)`), deduplicated CoW snapshot attribution (`HOLDS(8)`), and pre-drain gating.

## Known Limitations

- **Ephemeral live `keep`**: Changes made by `awayctl keep` live in kernel memory until `virtax-worker` restarts (at which point the worker reloads `worker.toml`). `awayctl keep` prints the matching `cluster.toml` snippet so you can persist the change when ready.
- **Root required**: `/dev/virtax-control` is root-only (`sudo awayctl ...`).
- **Writeback lock latency & PSI burst**: Tightening `keep` while gigabytes are actively writing out to SSD hit `2.64 ms` of kernel lock contention (versus `9 us` uncontended). On a 16 GiB host, the 200 MiB burst in Proof 3 did not push `psi_full_avg10` over `5.0`, so `tighten` transitions under high PSI are verified by the offline unit test suite.

## License

MIT. See [LICENSE](LICENSE).
