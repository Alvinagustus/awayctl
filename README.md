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

- **Exact backing-file path & `NO_LIMIT` semantics**: `Away.zig` checks byte-for-byte path equality on `PUT_AWAY(11)`, and there is no getter ioctl. Passing a mismatched path while idle silently reopens the file; passing an empty path disables `put_away` only when `keep` is `u64::MAX` (`no_limit`). `awayctl` reads `[own.put_away].file` directly from `/etc/virtax/worker.toml` by default, rejects `--disable` if combined with `<size>` or `--backing-file`, sends `u64::MAX` on `--disable`, and renders `u64::MAX` responses as `unlimited` (`null` in JSON).
- **`WRITTEN(6)` is never compiled in**: Virtax's `WRITTEN(6)` (`0x7806`) ioctl clears dirty marks and write-protects pages, which breaks live migration. It is completely absent from `awayctl-sys` and guarded by a unit test.
- **No silent truncation on large layers**: Live testing showed `HOLDS(8)` returns `-ENOSPC` while copying the exact required run count into `req.count`. `awayctl-sys` resizes the `AbiPages` buffer directly to `req.count` on the first retry (with a 4x fallback up to 1,048,576 entries) and queries `REGIONS(16)` in 4,096-entry pages (matching `control.zig`'s `most_listed = 4096`).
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
├── .github/workflows/ci.yml  # fmt, clippy, unit tests, and release build CI
├── crates/
│   ├── awayctl-sys/          # ABI 2 ioctl client, layout assertions, MockControl
│   └── awayctl/              # CLI, held.json CoW attribution, drain audit, watch loop
├── bench/
│   └── prove.sh              # Automated 3-proof live test harness
└── results/
    └── proof.json            # Full raw JSON output from bench/prove.sh on Virtax 0.1.21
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

All **38 unit tests** run offline against `MockControl`, covering ABI struct sizes, ioctl constants, the `WRITTEN(6)` ban, pagination deduplication, `-ENOSPC` direct `req.count` resize and fallback, CoW attribution math, `--disable` (`NO_LIMIT`) semantics, audit exit codes, and `watch` hysteresis (`full` and `some` PSI metrics).

## Commands

Every subcommand supports `--json`. Live runs require `sudo` because `/dev/virtax-control` is root-only.

| Command | What it does |
| :--- | :--- |
| `status` | Host-wide `HELD(12)` counters, `worker.toml` `put_away` config, and `/proc/pressure/memory` PSI. |
| `top` | Per-VM and per-region RAM (`held`), SSD (`away`), unique bytes, shared CoW bytes, and proportional share reconciled against `HELD(12)`. |
| `layers` | Deduplicated `HOLDS(8)` physical runs per layer, cross-region `refcount`, and `shared` vs `unique` classification. |
| `audit` | Checks active swap holders, global `put_away > 0`, unmapped orphan regions, and deep layer chains. With `--drain-check`, exits `2` on blockers and `0` when clear. |
| `keep <size>` | Atomically updates live `keep` via same-path `PUT_AWAY(11)` and prints the matching `cluster.toml` snippet. Use `--disable` to explicitly pass an empty path. |
| `watch` | Closed-loop PSI + swap-room hysteresis controller (`--min-keep`, `--max-keep`, `--initial-keep`, `--step`, `--psi-metric full\|some`, `--psi-high`, `--psi-low`, `--min-room`, `--cooldown`, `--dry-run`, `--log-file`). |

## Proof, not promises

Everything below was measured live on a Virtax `0.1.21` host (`full-fern`, Linux `6.18.0-boxd6`, 4 vCPU, 16 GiB RAM, 4 GiB SSD backing file) by running `bash bench/prove.sh`. The full raw output is committed in [results/proof.json](results/proof.json).

<img src="docs/assets/watch-hysteresis.png" alt="awayctl watch hysteresis controller live output" width="100%">

<sub>Live demo capture of <code>awayctl watch</code> stepping <code>keep</code> with cooldown gating and zero thrashing.</sub>

| Proof | Result | Measured on live Virtax `0.1.21` ([results/proof.json](results/proof.json)) |
| :--- | :--- | :--- |
| **1. Zero-drain `keep`** | PASS | `16 us` (`4 GiB -> 256 MiB`), `30 us` (`128 MiB` while 1.42 GiB swapped), `5.24 ms` (`4 GiB` relax under active writeback); 0 restarts, 0 `-EBUSY`, 6/6 VMM PIDs unchanged, heartbeats advancing |
| **2. CoW attribution & drain audit** | PASS | `663.66 MiB` shared frozen Point layer (`refcount: 2`) + `1.91 GiB` unique = `2.56 GiB` (**0 B** delta vs `HELD(12)`, 0 region drift); `audit --drain-check` exited `2` (6 blockers), then `0` after cleanup |
| **3. `watch` hysteresis** | PASS | 20 JSONL ticks in 20 s (`--psi-metric some`): 2 live `relax` (`768 -> 1024 MiB`, `6-16 us`), 6 live `tighten` (`1024 -> 256 MiB`, `8-14 us` under real kernel reclaim `psi_some_avg10` up to `12.60`), 8 `cooldown` skips, and 4 `hold` ticks at `--min-keep` |

<details>
<summary>Raw output details from <code>results/proof.json</code></summary>

- **MicroVMs**: `prove-hot-1` (`mch_35ff52b3bef5a8842c01`), `prove-hot-2` (`mch_c4330591d72f29287457`), `prove-cold-1` (`mch_a3f89cd6d20a8faca4d0`), `prove-cold-2` (`mch_91a5e5bc67a8194cc9ae`), `prove-sib-1` (`mch_76e614b303fb29e2448a`).
- **Proof 1**: VMM PIDs stayed identical (`13860`, `15576`, `15616`, `15657`, `15697`, `4763`). Heartbeats advanced `prove-hot-1: 5 -> 14` and `prove-hot-2: 1 -> 9`. `put_away` moved `0 B -> 1,522,532,352 B (1.42 GiB) -> 2,051,330,048 B (1.91 GiB) -> 2,049,818,624 B (1.91 GiB)`. Latencies: `[16, 30, 5239]` us (median `30 us`).
- **Proof 2**: Point `pnt_fe3c4eb9b35eceb257ba`. Shared layer `mch_a3f89cd6d20a8faca4d0.18f4cdb8dd4d0ef7` held `695,902,208 B` across `region-31` and `region-33`. Unique bytes = `2,050,576,384 B`. Kernel `in_memory + put_away` = `254,509,056 + 2,491,969,536 = 2,746,478,592 B` (`0 B` delta across 6 layers, 5/5 regions).
- **Proof 3**: Started at `768 MiB` with `--psi-metric some --psi-high 1.0 --psi-low 0.2`: idle `relax` `768 -> 896 -> 1024 MiB` (`6, 16 us`), then bounded cgroup memory reclaim pushed `psi_some_avg10` from `1.45` to `12.60`, triggering 6 live `tighten` steps `1024 -> 896 -> 768 -> 640 -> 512 -> 384 -> 256 MiB` (`9, 9, 9, 9, 8, 14 us`), interleaved with 8 `cooldown` skips and 4 `hold` ticks at `256 MiB`.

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
- **Writeback lock contention**: Under heavy active writeback to SSD, `PUT_AWAY(11)` can wait briefly on the module lock (`2.64-5.24 ms` vs `6-30 us` uncontended).
- **Room-floor guard under near-zero swap room**: Critical low-room guards (`room < min_room / 2`) are verified by offline unit tests rather than intentionally exhausting the host's 4 GiB swap file.

## License

MIT. See [LICENSE](LICENSE).
