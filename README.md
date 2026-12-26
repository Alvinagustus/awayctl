# awayctl

**Tune Virtax memory eviction without restarting your worker.** Run `awayctl keep 256MiB`, and microseconds later cold microVM pages move to SSD with zero VM restarts and zero dropped workloads. Inspect exactly which VMs share frozen Point memory, audit what will block a kernel-module upgrade, or let `awayctl watch` keep memory pressure under control automatically.

`awayctl` is a standalone Rust CLI for Virtax hosts, built for the [virtax holiday hackathon](https://virtax.dev/hackathon/). It speaks directly to Virtax's stock `/dev/virtax-control` interface (ABI >= 2): no kernel patches, no worker drain, and no external daemons.

## Why `awayctl`?

Virtax's `put_away` feature lets an overcommitted worker page cold microVM memory out to a local SSD backing file so you can run more VMs than physical RAM alone allows. In stock Virtax, operating `put_away` in production hits three practical blind spots:

1. **No live `keep` tuning**: Changing `keep` (the RAM ceiling before Virtax starts paging cold memory to SSD) requires editing `cluster.toml` and restarting `virtax-worker`, which drains or disrupts running microVMs.
2. **Aggregate-only memory visibility**: `vx node get` only reports host-wide totals (`Memory put away`, `Room to put away`). Operators cannot tell which microVMs hold RAM vs SSD swap slots, or how much memory is shared across frozen `Point` snapshots vs uniquely reclaimable if a VM stops.
3. **Blind kernel-module upgrades**: `virtax-install up` cannot replace `virtax_host.ko` while swapped pages or orphaned regions remain held, yet there is no built-in pre-flight tool listing which exact regions will block a drain.

### What `awayctl` Does

`awayctl` gives Virtax operators three concrete capabilities in a single Rust binary:

- **Zero-drain live `keep` control (`keep`, `watch`)**: Tighten or relax the host RAM ceiling on the fly in microseconds without draining the worker or restarting any microVM, either manually or via a bounded PSI + swap-room hysteresis loop.
- **Exact per-VM and CoW layer attribution (`status`, `top`, `layers`)**: Map kernel memory regions back to `mch_*` microVMs and shared `Point` ancestor layers, separating unique private bytes from shared CoW bytes with zero double-counting.
- **Actionable pre-drain auditing (`audit --drain-check`)**: Identify active swap holders, orphaned regions, and deep layer chains before maintenance, returning exit code `2` when blockers exist and `0` when the host is clean to drain.

| Metric | Verified Live Result (Virtax `0.1.21`) |
| :--- | :--- |
| Uncontended `keep` update | **9 us** (`6 us` relax; `2.64 ms` under active writeback) |
| Worker / VM disruption | **0** VM restarts, **0** `-EBUSY` errors, unchanged VMM PIDs |
| CoW attribution accuracy | **0 B** delta vs kernel totals across **2.56 GiB** (5 regions, 6 layers) |
| Offline test suite | **37/37** passed via `MockControl` |

## Architecture

```text
                     +-------------------------+
                     |         awayctl         |
                     |   crates/awayctl (CLI)  |
                     +------------+------------+
                                  |
         +------------------------+------------------------+
         |                        |                        |
         v                        v                        v
+-----------------+    +--------------------+    +--------------------+
| awayctl-sys     |    | Host Config & Meta |    | Kernel Pressure    |
| ioctl client    |    |                    |    |                    |
+--------+--------+    +---------+----------+    +---------+----------+
         |                       |                         |
         v                       |                         v
/dev/virtax-control              |               /proc/pressure/memory
(stock virtax_host.ko,           |               (some / full PSI)
 requires ABI >= 2)              +--> /etc/virtax/worker.toml
  HOLDS(8)                       |      (exact backing-file path)
  PUT_AWAY(11)                   +--> /var/lib/virtax/worker/held.json
  HELD(12)                              (region -> own + under[] stack)
  REGIONS(16)
```

### Workspace Layout

```text
.
├── Cargo.toml
├── crates/
│   ├── awayctl-sys/    # Client bindings for virtax_host.ko ABI >= 2, layout checks, MockControl
│   └── awayctl/        # CLI, held.json CoW attribution, drain checks, watch hysteresis loop
└── bench/
    └── prove.sh        # Automated 3-proof live verification harness (writes results/proof.json)
```

## Quick Start

### Prerequisites

- Linux Virtax worker with `/dev/virtax-control` and `/sys/module/virtax_host/parameters/abi >= 2`
- Root privileges (or `sudo`) for live ioctl access
- Rust toolchain (edition 2021)

### Build and Test

```bash
cargo build --release
cargo test --workspace
```

Unit tests run completely offline using `MockControl` (`37 passed; 0 failed`), covering struct sizes, ioctl constants, absence of `WRITTEN(6)`, region pagination deduplication, `-ENOSPC` buffer growth, CoW math, exit codes, `--disable` conflict guards, and watch hysteresis.

### Common Workflows

```bash
# 1. Check host-wide memory, put_away room, worker.toml config, and PSI
sudo ./target/release/awayctl status --json

# 2. See per-VM RAM, swap, unique, and shared CoW bytes
sudo ./target/release/awayctl top --sort total

# 3. Inspect deduplicated physical page runs across shared Point layers
sudo ./target/release/awayctl layers --shared-only

# 4. Pre-flight check before upgrading virtax_host.ko (exit 0 = clean, 2 = blockers)
sudo ./target/release/awayctl audit --drain-check --warn-layers 8

# 5. Adjust the live keep ceiling without draining the worker or restarting VMs
sudo ./target/release/awayctl keep 256MiB
sudo ./target/release/awayctl keep 4GiB --json

# 6. Run closed-loop PSI + swap-room hysteresis control
sudo ./target/release/awayctl watch \
  --min-keep 256MiB --max-keep 4GiB --initial-keep 768MiB \
  --step 128MiB --psi-high 5.0 --psi-low 0.5 \
  --min-room 256MiB --cooldown 2 --interval 1 --dry-run --json
```

## Commands

All subcommands support `--json` for structured output.

| Command | Purpose |
| :--- | :--- |
| `status` | Node-wide `HELD(12)` counters (`in_memory`, `put_away`, `room`, `layers`, `regions`), `worker.toml` config, and host PSI. |
| `top` | Per-VM and per-region RAM (`held`), swap (`away`), unique bytes, shared CoW bytes, and proportional share reconciled against `HELD(12)`. |
| `layers` | Deduplicated per-layer `HOLDS(8)` physical page runs, refcounts across regions, and `shared` vs `unique` classification. |
| `audit` | Checks active swap holders, global `put_away` blockers, orphan regions, and layer depth. With `--drain-check`, exits `2` on blockers and `0` when clean. |
| `keep <size>` | Atomically updates the live `put_away` keep ceiling via same-path `PUT_AWAY(11)`. Supports `--disable` (conflicts with `<size>` and `--backing-file`) to pass an empty path explicitly. |
| `watch` | Closed-loop PSI and swap-room hysteresis controller with configurable bounds, step size, cooldown, deadband thresholds, `--log-file`, and `--dry-run`. |

## How It Works Under the Hood

### Existing Virtax Kernel Interface (`virtax_host.ko` ABI >= 2)

`awayctl` does not modify the kernel or define a custom ABI. It calls the existing ioctls exposed by Virtax's stock `virtax_host.ko` module (which introduced `put_away` and `REGIONS(16)` in host module ABI version 2). All FFI structs in `crates/awayctl-sys` include compile-time `size_of` assertions matching `/usr/src/virtax-host-0.1.21/host.c`. Destructive dirty-tracking ioctl `WRITTEN(6)` (`0x7806`) is strictly banned and enforced by a unit test.

| ioctl | Code | Struct Size | Units | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `HOLDS(8)` | `0xC060_7808` | 96 B (`AbiHolds`), 16 B (`AbiPages`) | bytes | Physical page runs held by a named layer |
| `PUT_AWAY(11)` | `0xD020_780B` | 4128 B (`AbiPutAway`) | bytes | Update backing-file path and live `keep` ceiling |
| `HELD(12)` | `0xC028_780C` | 40 B (`AbiHeld`) | bytes | Node-wide `in_memory`, `put_away`, `room`, and counts |
| `REGIONS(16)` | `0xC028_7810` | 40 B (`AbiRegions`), 224 B (`AbiListed`) | `size`: B; `held`/`away`: 4 KiB pages | Paginated list of active kernel regions |

### Zero-Drain Atomic `keep`

Passing the exact backing-file path already configured in `/etc/virtax/worker.toml` to `PUT_AWAY(11)` hits `Away.zig`'s fast path: it updates the keep target with `@atomicStore` and calls `kernel.away.kick()` without draining the worker or returning `-EBUSY`. `awayctl` reads and preserves that exact path by default so live updates never trigger an accidental reopen or drain.

### Deduplicated CoW Attribution

1. Paginate `REGIONS(16)` (256 entries per call) and deduplicate entries by region name.
2. Join each region with `/var/lib/virtax/worker/held.json` (`own` plus `under[]`) to reconstruct its full layer stack.
3. Query `HOLDS(8)` once per distinct layer name; on `-ENOSPC`, grow the `AbiPages` buffer 4x per retry from 4,096 up to 1,048,576 entries (max 8 attempts).
4. Classify layers with `refcount > 1` as `shared` (reporting total and `total / refcount` bytes), then reconcile the deduplicated sum directly against `HELD(12)`.

### Security and Operational Boundaries

- **Root required**: `/dev/virtax-control` is root-only (`sudo awayctl ...`). Unprivileged runs exit cleanly with a permission error.
- **Ephemeral live state**: `awayctl keep` updates kernel runtime state in memory only; a `virtax-worker` restart reloads disk config, so `keep` prints the matching `cluster.toml` snippet.

## Verified Benchmarks (Live on Virtax `0.1.21`)

Testbed: `full-fern`, kernel `6.18.0-boxd6`, stock `virtax_host.ko` ABI 2, 4 vCPU, 16 GiB RAM, 4 GiB SSD `put_away` backing file.

| Proof | Result | Key Verified Metrics |
| :--- | :--- | :--- |
| **1. Zero-Drain Live `keep`** | PASS | `9 us` uncontended (`4 GiB -> 256 MiB`), `2.64 ms` active-eviction writeback (`128 MiB`), `6 us` relax (`4 GiB`); `0` restarts, `0` `-EBUSY` |
| **2. CoW Attribution & Drain Gate** | PASS | `665.12 MiB` shared frozen Point layer + `1.91 GiB` unique = `2.56 GiB` (**0 B** delta, `0` drift); `audit` exit `2 -> 0` |
| **3. Closed-Loop `watch` Hysteresis** | PASS | `10` JSONL events (10 s); `5` live `relax` transitions (`768 -> 1408 MiB`, `6-15 us` ioctl) + `5` `cooldown` skips (2 s honored) |

<details>
<summary>Raw verification details (from <code>bench/prove.sh</code>)</summary>

- **Machines**: `prove-hot-1` (`mch_50e5577a92e2843e8824`), `prove-hot-2` (`mch_49efed65ae1d1632265c`), `prove-cold-1` (`mch_f56875a210a400c09506`), `prove-cold-2` (`mch_f09fc6ae6a5f2202afb8`), `prove-sib-1` (`mch_628c2582b77ad8de930f`).
- **Proof 1**: VMM PIDs unchanged (`13088`, `13550`, `13591`, `13632`, `13672`, `4763`); heartbeats `prove-hot-1: 5 -> 14`, `prove-hot-2: 1 -> 9`. `put_away` progression: `0 B -> 1,505,755,136 B (1.40 GiB) -> 2,059,771,904 B (1.92 GiB) -> 2,042,138,624 B (1.90 GiB)`. Latencies: `[9, 2643, 6]` us (median `9 us`, max `2,643 us`).
- **Proof 2**: Point `pnt_ace419ddb734c3d20589`. Shared layer `mch_f56875a210a400c09506.18f4c8884db33b80` = `697,425,920 B` (`refcount: 2`, `region-26` + `region-28`). Unique bytes = `2,047,352,832 B`. Kernel `in_memory + put_away` = `253,468,672 + 2,491,310,080 = 2,744,778,752 B` (exact `0 B` delta vs `HOLDS(8)` across 6 layers, 5/5 regions). `audit --drain-check` exited `2` (6 blockers: 1 global + 5 regions), then `0` after cleanup (`0` blockers, `0` regions, `0 B` `put_away`).
- **Proof 3**: `exit_code: 124` from `timeout`; `psi_full_avg10 = 0.00 <= 0.50`; `relax` steps `768 -> 896 -> 1024 -> 1152 -> 1280 -> 1408 MiB` with `ioctl_us`: `[7, 6, 15, 8, 7]`.

</details>

To reproduce the live 3-proof benchmark (requires `vx`, a running `virtax-worker`, and `VIRTAX_API_KEY`):

```bash
bash bench/prove.sh
```

The harness provisions temporary microVMs and a Point, executes Proofs 1 to 3, writes `results/proof.json`, restores `keep` to `4GiB`, removes all temporary resources, and verifies `audit --drain-check` exits `0`.

## Built During the Hackathon & Limitations

### Built From Scratch

- `crates/awayctl-sys`: safe Rust client bindings for `virtax_host.ko`'s `HOLDS(8)`, `PUT_AWAY(11)`, `HELD(12)`, and `REGIONS(16)` ioctls, compile-time layout checks, `-ENOSPC` retry growth, pagination deduplication, and `MockControl`.
- `crates/awayctl`: six-subcommand CLI, `held.json` CoW join and reconciliation engine, drain-blocker gating (`exit 0` vs `2`), and closed-loop hysteresis controller.
- `bench/prove.sh`: automated end-to-end 3-proof harness and cleanup verifier.

Unlike read-only Virtax telemetry tools, `awayctl` adds active zero-drain `PUT_AWAY(11)` control (`keep` and `watch`), byte-exact CoW deduplication against `HELD(12)`, and deterministic pre-drain gating.

### Known Limitations

- Live `keep` changes are ephemeral across `virtax-worker` restarts until persisted in `worker.toml` / `cluster.toml`.
- Root privileges are required to open `/dev/virtax-control`.
- In Proof 1, tightening to `128 MiB` during active eviction hit writeback lock contention (`2.64 ms` vs `9 us` uncontended); in Proof 3, a 200 MiB burst on a 16 GiB host did not raise `psi_full_avg10` past `5.0`, so `tighten` transitions under PSI pressure are verified by offline unit tests rather than the live run.
