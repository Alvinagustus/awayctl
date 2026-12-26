# awayctl

**Tune Virtax's memory ceiling in 9 microseconds, without draining the worker.**

A Virtax worker with `put_away` pages cold microVM memory to local SSD once RAM crosses `keep`. Normally, changing `keep` means editing `cluster.toml` and restarting `virtax-worker`, which drains the host. With `awayctl`, `awayctl keep 256MiB` passes the active backing-file path straight to `/dev/virtax-control`: the kernel atomically updates `keep` and kicks eviction in **9 us**, moving 1.40 GiB to SSD while every microVM stays running on the exact same VMM PID.

<img src="docs/assets/keep-live.png" alt="awayctl keep 256MiB updating Virtax put_away atomically in 9 us on full-fern" width="100%">

<sub>Live run on Virtax 0.1.21 (Linux 6.18.0-boxd6, 4 vCPU, 16 GiB RAM, 4 GiB SSD backing file): dropping <code>keep</code> from 4.00 GiB to 256 MiB completes in 9 us with zero VM restarts and zero <code>-EBUSY</code> errors.</sub>

**Demo video (2:34):** [Watch on YouTube](https://youtu.be/zVQCIzUI_Sw)

Built for the [virtax holiday hackathon](https://virtax.dev/hackathon/). No kernel patches, no external daemons: just a standalone Rust CLI talking directly to stock `virtax_host.ko` (ABI 2+).

- **Zero-drain live `keep` (`keep`)**: Hits `Away.zig`'s same-path fast path (`@atomicStore` + `kernel.away.kick()`), updating the ceiling even while gigabytes are actively swapped out (`2.64 ms` under heavy writeback, `6 us` when relaxing).
- **Per-VM and shared snapshot accounting (`top`, `layers`)**: `vx node get` only reports host-wide totals. `awayctl` joins `REGIONS(16)` and `HOLDS(8)` with `/var/lib/virtax/worker/held.json` (`own` + `under[]`) to separate private per-VM bytes from shared frozen `Point` layers, reconciling to **0 B** delta against `HELD(12)`.
- **Pre-upgrade drain gate (`audit --drain-check`)**: `virtax-install up` refuses to swap `virtax_host.ko` while swapped pages or leftover regions remain held. `audit` lists every active blocker and exits `2` when blocked, `0` when clean.
- **Bounded auto-tuning (`watch`)**: Reads `/proc/pressure/memory` (PSI) and `HELD(12)` swap room, stepping `keep` up or down inside hard `--min-keep`/`--max-keep` bounds with deadband and cooldown timers.

## Why it doesn't break the host

Touching a live hypervisor kernel module requires strict guardrails. `awayctl` enforces four of them by design:

- **Exact backing-file path from disk**: `Away.zig` checks byte-for-byte path equality on `PUT_AWAY(11)`, and there is no getter ioctl. Passing a mismatched path while idle silently reopens the file; passing an empty path disables `put_away`. `awayctl` reads `[own.put_away].file` directly from `/etc/virtax/worker.toml` by default, and rejects `--disable` if combined with `<size>` or `--backing-file`.
- **`WRITTEN(6)` is never compiled in**: Virtax's `WRITTEN(6)` (`0x7806`) ioctl clears dirty marks and write-protects pages, which breaks live migration. It is completely absent from `awayctl-sys` and guarded by a unit test.
- **No silent truncation on large layers**: Live testing showed `HOLDS(8)` returns `-ENOSPC` when a layer has more physical page runs than the caller's buffer. `awayctl-sys` automatically grows the `AbiPages` buffer 4x per retry (4,096 up to 1,048,576 entries, capped at 8 attempts) and caps `REGIONS(16)` pagination at 256 pages.
- **Compile-time ABI layout checks**: Every `#[repr(C)]` struct carries `size_of` assertions matching `/usr/src/virtax-host-0.1.21/host.c`, and page-to-byte conversion (`AbiListed.held` / `away` in 4 KiB pages vs `HELD` / `HOLDS` / `PUT_AWAY` in bytes) is isolated inside `awayctl-sys`.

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

| ioctl | Code | Struct Size | Units | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `HOLDS(8)` | `0xC060_7808` | 96 B (`AbiHolds`), 16 B (`AbiPages`) | bytes | Physical page runs held by a named layer |
| `PUT_AWAY(11)` | `0xD020_780B` | 4128 B (`AbiPutAway`) | bytes | Backing-file path and live `keep` ceiling |
| `HELD(12)` | `0xC028_780C` | 40 B (`AbiHeld`) | bytes | Node-wide `in_memory`, `put_away`, `room`, and counts |
| `REGIONS(16)` | `0xC028_7810` | 40 B (`AbiRegions`), 224 B (`AbiListed`) | `size`: B; `held`/`away`: 4 KiB pages | Paginated list of active kernel regions |

```text
.
├── Cargo.toml
├── crates/
│   ├── awayctl-sys/    # ABI 2 ioctl client, layout assertions, MockControl
│   └── awayctl/        # CLI, held.json CoW attribution, drain audit, watch loop
└── bench/
    └── prove.sh        # Automated 3-proof live test harness (writes results/proof.json)
```

## Install & quick start

### Prerequisites

- A Linux x86-64 Virtax worker with `/dev/virtax-control` and host module ABI 2 or later (`cat /sys/module/virtax_host/parameters/abi`)
- `put_away` configured on the worker (`/etc/virtax/worker.toml`)
- `sudo` / root access (required to open `/dev/virtax-control`)
- Rust toolchain (edition 2021; `cargo` + `rustc`)

### Clone, build & install

```bash
git clone https://github.com/Alvinagustus/awayctl.git
cd awayctl
cargo build --release
sudo install -m 755 target/release/awayctl /usr/local/bin/awayctl
```

### Run on any Virtax worker

```bash
# 1. Confirm host module ABI >= 2
cat /sys/module/virtax_host/parameters/abi

# 2. Check node-wide memory, put_away room, worker.toml config, and PSI
sudo awayctl status --json

# 3. Inspect per-VM RAM vs SSD swap and shared Point layers
sudo awayctl top --sort total
sudo awayctl layers --shared-only

# 4. Pre-flight check before upgrading virtax_host.ko (exit 0 = clean, 2 = blockers)
sudo awayctl audit --drain-check --warn-layers 8

# 5. Adjust the live keep ceiling without draining the worker or restarting VMs
sudo awayctl keep 256MiB

# 6. Run closed-loop PSI and swap-room hysteresis control (dry-run first)
sudo awayctl watch \
  --min-keep 256MiB --max-keep 4GiB --initial-keep 768MiB \
  --step 128MiB --psi-high 5.0 --psi-low 0.5 \
  --min-room 256MiB --cooldown 2 --interval 1 --dry-run --json
```

### Run offline tests (no Virtax host required)

```bash
cargo test --workspace
```

All **37 unit tests** run offline against `MockControl`, covering ABI struct sizes, ioctl constants, the `WRITTEN(6)` ban, pagination deduplication, `-ENOSPC` buffer growth, CoW attribution math, `--disable` conflicts, audit exit codes, and `watch` hysteresis.

## Commands

Every subcommand supports `--json`. Live runs require `sudo` because `/dev/virtax-control` is root-only.

| Command | What it does |
| :--- | :--- |
| `status` | Host-wide `HELD(12)` counters, `worker.toml` `put_away` config, and `/proc/pressure/memory` PSI. |
| `top` | Per-VM and per-region RAM (`held`), SSD (`away`), unique bytes, shared CoW bytes, and proportional share reconciled against `HELD(12)`. |
| `layers` | Deduplicated `HOLDS(8)` physical runs per layer, cross-region `refcount`, and `shared` vs `unique` classification. |
| `audit` | Checks active swap holders, global `put_away > 0`, unmapped orphan regions, and deep layer chains. With `--drain-check`, exits `2` on blockers and `0` when clear. |
| `keep <size>` | Atomically updates live `keep` via same-path `PUT_AWAY(11)` and prints the matching `cluster.toml` snippet. Use `--disable` to explicitly pass an empty path. |
| `watch` | Closed-loop PSI + swap-room hysteresis controller (`--min-keep`, `--max-keep`, `--initial-keep`, `--step`, `--psi-high`, `--psi-low`, `--min-room`, `--cooldown`, `--dry-run`, `--log-file`). |

## Proof, not promises

Everything below was measured live on a Virtax `0.1.21` host (`full-fern`, Linux `6.18.0-boxd6`, 4 vCPU, 16 GiB RAM, 4 GiB SSD backing file) by running `bash bench/prove.sh`.

<img src="docs/assets/watch-hysteresis.png" alt="awayctl watch stepping keep from 768 MiB to 1408 MiB across 5 live relax calls and 5 cooldown skips" width="100%">

<sub>Proof 3 live run: <code>awayctl watch --initial-keep 768MiB</code> executing 5 live <code>relax</code> calls (6 to 15 us each) interleaved with 5 cooldown skips over 10 seconds, zero thrashing.</sub>

| Proof | Result | Measured on live Virtax `0.1.21` |
| :--- | :--- | :--- |
| **1. Zero-drain `keep`** | PASS | `9 us` (`4 GiB -> 256 MiB`), `2.64 ms` (`128 MiB` while 1.40 GiB actively evicting), `6 us` (`4 GiB` relax); 0 restarts, 0 `-EBUSY`, 6/6 VMM PIDs unchanged, heartbeats advancing |
| **2. CoW attribution & drain audit** | PASS | `665.12 MiB` shared frozen Point layer (`refcount: 2`) + `1.91 GiB` unique = `2.56 GiB` (**0 B** delta vs `HELD(12)`, 0 region drift); `audit --drain-check` exited `2` (6 blockers), then `0` after cleanup |
| **3. `watch` hysteresis** | PASS | 10 JSONL ticks in 10 s: 5 `relax` transitions (`768 -> 1408 MiB`, `6-15 us`) + 5 `cooldown` skips honoring the 2 s timer |

<details>
<summary>Raw output details from <code>bench/prove.sh</code></summary>

- **MicroVMs**: `prove-hot-1` (`mch_50e5577a92e2843e8824`), `prove-hot-2` (`mch_49efed65ae1d1632265c`), `prove-cold-1` (`mch_f56875a210a400c09506`), `prove-cold-2` (`mch_f09fc6ae6a5f2202afb8`), `prove-sib-1` (`mch_628c2582b77ad8de930f`).
- **Proof 1**: VMM PIDs stayed identical (`13088`, `13550`, `13591`, `13632`, `13672`, `4763`). Heartbeats advanced `prove-hot-1: 5 -> 14` and `prove-hot-2: 1 -> 9`. `put_away` moved `0 B -> 1,505,755,136 B (1.40 GiB) -> 2,059,771,904 B (1.92 GiB) -> 2,042,138,624 B (1.90 GiB)`. Latencies: `[9, 2643, 6]` us (median `9 us`).
- **Proof 2**: Point `pnt_ace419ddb734c3d20589`. Shared layer `mch_f56875a210a400c09506.18f4c8884db33b80` held `697,425,920 B` across `region-26` and `region-28`. Unique bytes = `2,047,352,832 B`. Kernel `in_memory + put_away` = `253,468,672 + 2,491,310,080 = 2,744,778,752 B` (`0 B` delta across 6 layers, 5/5 regions).
- **Proof 3**: `psi_full_avg10 = 0.00 <= 0.50`; `relax` steps `768 -> 896 -> 1024 -> 1152 -> 1280 -> 1408 MiB` with ioctl times `[7, 6, 15, 8, 7]` us.

</details>

To run the full live proof harness yourself (requires `vx`, a running `virtax-worker`, and `VIRTAX_API_KEY`):

```bash
bash bench/prove.sh
```

`prove.sh` spins up temporary Alpine microVMs and a Point, runs Proofs 1 to 3, writes `results/proof.json`, restores `keep` to `4GiB`, removes all temporary VMs and disks, and verifies `audit --drain-check` exits `0`.

## What was built for the hackathon

Everything in this repository was written from scratch for the virtax holiday hackathon (`crates/awayctl-sys`, `crates/awayctl`, and `bench/prove.sh`). Unlike read-only telemetry tools, `awayctl` focuses on active zero-drain `PUT_AWAY(11)` control (`keep` and `watch`), deduplicated `HOLDS(8)` CoW attribution reconciled against `HELD(12)`, and deterministic pre-drain gating.

## Known limits

- **Live `keep` is ephemeral**: `awayctl keep` updates kernel memory only; a `virtax-worker` restart reloads `/etc/virtax/worker.toml`. `keep` prints the matching `cluster.toml` snippet when you want to persist the change.
- **Root required**: `/dev/virtax-control` is owned by `root:root` (`0600`).
- **Writeback lock contention**: Tightening `keep` to `128 MiB` while 1.40 GiB was actively writing out to SSD took `2.64 ms` (vs `9 us` uncontended and `6 us` on relax).
- **Live PSI threshold**: On a 16 GiB host, Proof 3's 200 MiB burst kept `psi_full_avg10` at `0.00` (exercising live `relax` + `cooldown`); `tighten` transitions under high PSI and critical low-room guards are verified by the offline unit tests.

## License

MIT. See [LICENSE](LICENSE).
