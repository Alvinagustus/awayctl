# awayctl

Live host-side control plane for Virtax `put_away` memory overcommit. Adjust the host RAM ceiling (`keep`) in microseconds with zero worker drain or VM restarts, break down per-VM and shared `Point` snapshot memory accurately, audit drain blockers before kernel-module upgrades, and automate memory pressure control via a bounded PSI hysteresis loop.

`awayctl` is a standalone Rust CLI built for the [virtax holiday hackathon](https://virtax.dev/hackathon/). It talks directly to Virtax's stock `/dev/virtax-control` interface (host module ABI 2+) with no kernel patches, no worker drain, and no external daemons.

![Live zero-drain awayctl keep update in 9 us](docs/assets/keep-live.png)

## Why `awayctl`?

Virtax's `put_away` subsystem lets an overcommitted worker page cold microVM memory out to a local SSD backing file so a host can run more VMs than physical RAM alone allows. Operating `put_away` on a live host exposes three practical gaps:

1. **No live `keep` tuning**: Changing the RAM ceiling (`keep`) normally requires editing `cluster.toml` and restarting `virtax-worker`, which drains or interrupts running microVMs.
2. **Host-wide totals only**: `vx node get` reports aggregate `Memory put away` and `Room to put away`, without showing which microVMs hold RAM vs SSD slots or separating shared frozen `Point` layers from private per-VM memory.
3. **No pre-drain visibility before upgrades**: `virtax-install up` refuses to swap `virtax_host.ko` while swapped pages or leftover regions remain held, with no built-in pre-flight check listing what is blocking the drain.

`awayctl` addresses all three in a single Rust binary:

- **Zero-drain live `keep` updates (`keep`, `watch`)**: Tightens or relaxes the host RAM ceiling in microseconds while microVMs stay running, either manually or via a bounded PSI and swap-room hysteresis loop.
- **Per-VM and CoW snapshot attribution (`status`, `top`, `layers`)**: Maps kernel memory regions back to `mch_*` microVMs and shared `Point` ancestor layers, separating unique private memory from shared CoW memory with zero double-counting.
- **Pre-drain safety checks (`audit --drain-check`)**: Detects active swap holders, unmapped orphan regions, and deep layer chains before maintenance, returning exit code `2` when blocked and `0` when the host is clean to drain.

| Metric | Verified Live Result (Virtax `0.1.21`) |
| :--- | :--- |
| Uncontended `keep` update | **9 us** (`6 us` relax; `2.64 ms` under active writeback) |
| Worker and VM disruption | **0** VM restarts, **0** `-EBUSY` errors, 6/6 VMM PIDs unchanged |
| CoW attribution accuracy | **0 B** delta vs kernel totals across **2.56 GiB** (5 regions, 6 layers) |
| Offline test suite | **37/37** passing via `MockControl` |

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
│   ├── awayctl-sys/    # Safe Rust client for virtax_host.ko ABI 2 ioctls, layout checks, MockControl
│   └── awayctl/        # CLI, held.json CoW attribution, drain checks, and watch hysteresis loop
└── bench/
    └── prove.sh        # Automated 3-proof live verification harness (writes results/proof.json)
```

## Quick Start

### Prerequisites

- A Linux Virtax worker with `/dev/virtax-control` and `/sys/module/virtax_host/parameters/abi >= 2`
- Root privileges (`sudo`) for `/dev/virtax-control` ioctl access
- Rust toolchain (edition 2021)

### Build and Test

```bash
cargo build --release
cargo test --workspace
```

All 37 unit tests run offline using `MockControl`, covering ABI struct sizes, ioctl constants, the strict ban on `WRITTEN(6)`, region pagination deduplication, `-ENOSPC` buffer growth, CoW attribution math, `--disable` conflict guards, audit exit codes, and `watch` hysteresis logic.

### Common Workflows

All subcommands support `--json` for structured output and scripting.

```bash
# 1. Host summary: RAM, swapped memory, swap room, worker.toml config, and PSI
sudo ./target/release/awayctl status --json

# 2. Per-VM RAM, SSD swap, unique private bytes, and shared CoW bytes
sudo ./target/release/awayctl top --sort total

# 3. Deduplicated physical page runs across shared Point layers
sudo ./target/release/awayctl layers --shared-only

# 4. Pre-flight check before upgrading virtax_host.ko (exit 0 = clean, 2 = blockers)
sudo ./target/release/awayctl audit --drain-check --warn-layers 8

# 5. Adjust the live keep ceiling without draining the worker or restarting VMs
sudo ./target/release/awayctl keep 256MiB
sudo ./target/release/awayctl keep 4GiB --json

# 6. Run bounded PSI and swap-room hysteresis control
sudo ./target/release/awayctl watch \
  --min-keep 256MiB --max-keep 4GiB --initial-keep 768MiB \
  --step 128MiB --psi-high 5.0 --psi-low 0.5 \
  --min-room 256MiB --cooldown 2 --interval 1 --dry-run --json
```

### Command Reference

| Command | Description |
| :--- | :--- |
| `status` | Displays node-wide `HELD(12)` totals (`in_memory`, `put_away`, `room`, `layers`, `regions`), `worker.toml` settings, and `/proc/pressure/memory` PSI. |
| `top` | Breaks down each VM and region by RAM (`held`), SSD (`away`), unique bytes, shared CoW bytes, and proportional share reconciled against `HELD(12)`. |
| `layers` | Lists deduplicated `HOLDS(8)` physical page runs per layer, cross-region `refcount`, and `shared` vs `unique` classification. |
| `audit` | Flags active swap holders, global `put_away > 0`, unmapped orphan regions, and deep layer chains. With `--drain-check`, exits `2` on blockers and `0` when clear. |
| `keep <size>` | Atomically updates the live `keep` ceiling via same-path `PUT_AWAY(11)`. Supports `--disable` (conflicts with `<size>` and `--backing-file`) to pass an empty path explicitly. |
| `watch` | Runs a closed-loop PSI and swap-room hysteresis controller with configurable bounds, step size, cooldown, deadband thresholds, `--log-file`, and `--dry-run`. |

## How It Works Under the Hood

### Kernel Interface (`virtax_host.ko` ABI >= 2)

`awayctl` uses the existing ioctls exposed by Virtax's stock `virtax_host.ko` module. All FFI structs in `crates/awayctl-sys` include compile-time `size_of` assertions matching `/usr/src/virtax-host-0.1.21/host.c`. Destructive dirty-tracking ioctl `WRITTEN(6)` (`0x7806`) is strictly banned at the ABI layer and enforced by a unit test so live migration state is never disturbed.

| ioctl | Code | Struct Size | Units | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `HOLDS(8)` | `0xC060_7808` | 96 B (`AbiHolds`), 16 B (`AbiPages`) | bytes | Physical page runs held by a named memory layer |
| `PUT_AWAY(11)` | `0xD020_780B` | 4128 B (`AbiPutAway`) | bytes | Set backing-file path and live `keep` ceiling |
| `HELD(12)` | `0xC028_780C` | 40 B (`AbiHeld`) | bytes | Node-wide `in_memory`, `put_away`, `room`, and counts |
| `REGIONS(16)` | `0xC028_7810` | 40 B (`AbiRegions`), 224 B (`AbiListed`) | `size`: B; `held`/`away`: 4 KiB pages | Paginated list of active kernel regions |

### Zero-Drain Atomic `keep`

Passing the exact backing-file path configured in `/etc/virtax/worker.toml` to `PUT_AWAY(11)` hits `Away.zig`'s fast path: it updates `keep` via `@atomicStore` and calls `kernel.away.kick()` without draining the worker or returning `-EBUSY`. Because the kernel does not expose a path-getter ioctl, `awayctl` reads `[own.put_away].file` directly from `worker.toml` by default so live updates never trigger an accidental file reopen.

### Deduplicated CoW Snapshot Attribution

When multiple microVMs share a frozen `Point` base layer, summing per-VM numbers naively double-counts the shared memory. `awayctl` resolves this cleanly:

1. Paginates `REGIONS(16)` (256 entries per call) and deduplicates entries by region name.
2. Joins each region with `/var/lib/virtax/worker/held.json` (`own` plus its `under[]` ancestor chain).
3. Queries `HOLDS(8)` once per distinct layer name; on `-ENOSPC`, grows the `AbiPages` buffer 4x per retry from 4,096 up to 1,048,576 entries (max 8 attempts).
4. Classifies layers with `refcount > 1` as `shared` (reporting both total and proportional `total / refcount` bytes) and reconciles the deduplicated sum directly against `HELD(12)`.

## Verified Live Benchmarks

Measured on a live Virtax `0.1.21` host (`full-fern`, Linux `6.18.0-boxd6`, stock `virtax_host.ko` ABI 2, 4 vCPU, 16 GiB RAM, 4 GiB SSD `put_away` backing file).

![Closed-loop awayctl watch hysteresis progression from 768 MiB to 1408 MiB](docs/assets/watch-hysteresis.png)

| Proof | Result | Verified Metrics |
| :--- | :--- | :--- |
| **1. Zero-Drain Live `keep`** | PASS | `9 us` uncontended (`4 GiB -> 256 MiB`), `2.64 ms` active-eviction writeback (`128 MiB`), `6 us` relax (`4 GiB`); `0` restarts, `0` `-EBUSY`, 6/6 VMM PIDs unchanged |
| **2. CoW Attribution & Drain Gate** | PASS | `665.12 MiB` shared frozen Point layer (`refcount: 2`) + `1.91 GiB` unique = `2.56 GiB` (**0 B** delta, `0` drift); `audit --drain-check` exit `2 -> 0` |
| **3. Closed-Loop `watch` Hysteresis** | PASS | `10` JSONL events (10 s); `5` live `relax` steps (`768 -> 1408 MiB`, `6-15 us` each) + `5` `cooldown` skips (2 s cooldown respected) |

<details>
<summary>Raw verification details (from <code>bench/prove.sh</code>)</summary>

- **Machines**: `prove-hot-1` (`mch_50e5577a92e2843e8824`), `prove-hot-2` (`mch_49efed65ae1d1632265c`), `prove-cold-1` (`mch_f56875a210a400c09506`), `prove-cold-2` (`mch_f09fc6ae6a5f2202afb8`), `prove-sib-1` (`mch_628c2582b77ad8de930f`).
- **Proof 1**: VMM PIDs unchanged (`13088`, `13550`, `13591`, `13632`, `13672`, `4763`); heartbeats advanced `prove-hot-1: 5 -> 14`, `prove-hot-2: 1 -> 9`. `put_away` moved `0 B -> 1,505,755,136 B (1.40 GiB) -> 2,059,771,904 B (1.92 GiB) -> 2,042,138,624 B (1.90 GiB)`. Ioctl latencies: `[9, 2643, 6]` us (median `9 us`).
- **Proof 2**: Point `pnt_ace419ddb734c3d20589`. Shared layer `mch_f56875a210a400c09506.18f4c8884db33b80` = `697,425,920 B` (`refcount: 2`, `region-26` + `region-28`). Unique bytes = `2,047,352,832 B`. Kernel `in_memory + put_away` = `253,468,672 + 2,491,310,080 = 2,744,778,752 B` (`0 B` delta across 6 layers, 5/5 regions). `audit --drain-check` exited `2` (6 blockers), then `0` after cleanup (`0` blockers, `0` regions, `0 B` `put_away`).
- **Proof 3**: `psi_full_avg10 = 0.00 <= 0.50`; `relax` steps `768 -> 896 -> 1024 -> 1152 -> 1280 -> 1408 MiB` with ioctl times `[7, 6, 15, 8, 7]` us.

</details>

To reproduce all three proofs on a live host (requires `vx`, a running `virtax-worker`, and `VIRTAX_API_KEY`):

```bash
bash bench/prove.sh
```

The harness provisions temporary Alpine microVMs and a Point, runs Proofs 1 to 3, writes `results/proof.json`, restores `keep` to `4GiB`, removes all temporary VMs and disks, and verifies `audit --drain-check` exits `0`.

## What Was Built During the Hackathon

All code in this repository was written from scratch for the virtax holiday hackathon:

- `crates/awayctl-sys`: Safe Rust bindings for `virtax_host.ko` ABI 2 (`HOLDS`, `PUT_AWAY`, `HELD`, `REGIONS`), compile-time layout checks, `-ENOSPC` retry growth, pagination deduplication, and `MockControl`.
- `crates/awayctl`: Six-subcommand CLI, `held.json` CoW attribution and reconciliation engine, pre-drain audit gate, and `watch` hysteresis controller.
- `bench/prove.sh`: End-to-end live 3-proof benchmark harness and cleanup verifier.

Unlike read-only telemetry tools, `awayctl` combines active zero-drain `PUT_AWAY(11)` control (`keep` and `watch`), byte-exact CoW snapshot deduplication (`HOLDS(8)`), and deterministic pre-drain gating.

## Known Limitations

- **Ephemeral live state**: `awayctl keep` updates kernel runtime state in memory only; a `virtax-worker` restart reloads `worker.toml`, so `keep` prints the matching `cluster.toml` snippet for persistence.
- **Root required**: `/dev/virtax-control` is root-only (`sudo awayctl ...`).
- **Writeback lock contention and PSI threshold**: Tightening `keep` to `128 MiB` during active eviction hit `2.64 ms` of kernel writeback-lock contention (vs `9 us` uncontended). On a 16 GiB host, the 200 MiB burst in Proof 3 did not raise `psi_full_avg10` past `5.0`, so `tighten` transitions under high PSI are verified by the offline unit test suite.

## License

MIT. See [LICENSE](LICENSE).
