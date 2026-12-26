# awayctl

**Tune Virtax's memory ceiling in microseconds, without draining the worker.**

A Virtax worker with `put_away` pages cold microVM memory to local SSD once RAM crosses `keep`. Normally, changing `keep` means editing `cluster.toml` and restarting `virtax-worker`, which drains the host. With `awayctl`, `awayctl keep 256MiB` passes the active backing-file path straight to `/dev/virtax-control`: the kernel atomically updates `keep` and kicks eviction in **13 us** (median **9 us** across all three Proof 1 calls), moving 1.23 GiB to SSD while every microVM stays running on the exact same VMM PID.

```text
$ sudo awayctl keep 256MiB --json
{
  "file": "/var/lib/virtax/away/memory",
  "disabled": false,
  "previous_keep_bytes": 4294967296,
  "requested_keep_bytes": 268435456,
  "keeping_bytes": 268435456,
  "room_bytes": 4294967296,
  "latency_us": 13,
  "ephemeral": true
}
```

<sub>Verbatim output from [results/proof.json](results/proof.json) on Virtax 0.1.21 (Linux 6.18.0-boxd6, 4 vCPU, 16 GiB RAM, 4 GiB SSD backing file): dropping <code>keep</code> from 4.00 GiB to 256 MiB completes in 13 us with zero VM restarts and zero <code>-EBUSY</code> errors.</sub>

**Demo video (2:34):** [Watch on YouTube](https://youtu.be/zVQCIzUI_Sw)

Built for the [virtax holiday hackathon](https://virtax.dev/hackathon/). No kernel patches, no external daemons: just a standalone Rust CLI talking directly to stock `virtax_host.ko` (ABI 2+).

- **Zero-drain live `keep` (`keep`)**: Hits `Away.zig`'s same-path fast path (`@atomicStore` + `kernel.away.kick()`), updating the ceiling even while gigabytes are actively swapped out (`13 us`, `3 us`, and `9 us` in [results/proof.json](results/proof.json)). Rejects `keep 0` unless `--allow-zero` is passed, and parses `K`/`M`/`G`/`T` as binary IEC units matching Virtax (`4G` = 4 GiB).
- **Per-VM and shared snapshot accounting (`top`, `layers`)**: `vx node get` only reports host-wide totals. `awayctl` joins `REGIONS(16)` and `HOLDS(8)` with `/var/lib/virtax/worker/held.json` (`own` + `under[]`) to separate private per-VM bytes from shared frozen `Point` layers, reconciling to **0 B** delta against `HELD(12)`.
- **Pre-upgrade drain gate (`audit --drain-check`)**: Matches `virtax-install up`'s module-swap gate (`put_away == 0`, `regions == 0`, `layers == 0`). Lists every active region, swapped page holder, orphan region, and deep layer chain, exiting `2` when blocked and `0` when clean.
- **Bounded auto-tuning (`watch`)**: Syncs `--initial-keep` to the kernel on startup (`init`), reads `/proc/pressure/memory` (PSI) and `HELD(12)` swap room, steps `keep` inside `--min-keep`/`--max-keep` bounds with deadband and cooldown timers, and optionally restores `worker.toml`'s ceiling on exit (`--restore-on-exit`).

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
| `audit` | Checks active live regions, active swap holders, global `put_away > 0`, orphan regions/layers, and deep layer chains. With `--drain-check`, exits `2` on blockers and `0` only when `put_away == 0 && regions == 0 && layers == 0`. |
| `keep <size>` | Atomically updates live `keep` via same-path `PUT_AWAY(11)` and prints the matching `cluster.toml` snippet. Refuses `0` unless `--allow-zero` is passed; use `--disable` to pass an empty path + `NO_LIMIT` (`u64::MAX`). |
| `watch` | Closed-loop PSI + swap-room hysteresis controller (`--min-keep`, `--max-keep`, `--initial-keep`, `--step`, `--psi-metric full\|some`, `--psi-high`, `--psi-low`, `--min-room`, `--cooldown`, `--restore-on-exit`, `--dry-run`, `--log-file`). |

## Proof, not promises

Everything below was measured live on a Virtax `0.1.21` host (`full-fern`, Linux `6.18.0-boxd6`, 4 vCPU, 16 GiB RAM, 4 GiB SSD backing file) by running `bash bench/prove.sh`. The full raw output is committed in [results/proof.json](results/proof.json).

```text
# Proof 3 applied transitions from results/proof.json (awayctl watch --initial-keep 768MiB --restore-on-exit):
init    psi_some=0.00  768 MiB ->  768 MiB  ioctl=6us
relax   psi_some=0.00  768 MiB ->  896 MiB  ioctl=3us
relax   psi_some=0.00  896 MiB -> 1024 MiB  ioctl=14us
tighten psi_some=4.16 1024 MiB ->  896 MiB  ioctl=12us
tighten psi_some=7.57  896 MiB ->  768 MiB  ioctl=9us
tighten psi_some=7.47  768 MiB ->  640 MiB  ioctl=8us
tighten psi_some=6.66  640 MiB ->  512 MiB  ioctl=13us
tighten psi_some=5.45  512 MiB ->  384 MiB  ioctl=13us
tighten psi_some=4.46  384 MiB ->  256 MiB  ioctl=13us
restore psi_some=2.45  256 MiB -> 4096 MiB  ioctl=6us
```

| Proof | Result | Measured on live Virtax `0.1.21` ([results/proof.json](results/proof.json)) |
| :--- | :--- | :--- |
| **1. Zero-drain `keep`** | PASS | `13 us` (`4 GiB -> 256 MiB`), `3 us` (`128 MiB` while 1.23 GiB swapped), `9 us` (`4 GiB` relax); median `9 us`, 0 restarts, 0 `-EBUSY`, 6/6 VMM PIDs unchanged, heartbeats advancing |
| **2. CoW attribution & drain audit** | PASS | `701.76 MiB` shared frozen Point layer (`refcount: 2`) + `1.83 GiB` unique = `2.52 GiB` (**0 B** delta vs `HELD(12)`, 0 region drift); `audit --drain-check` exited `2` (9 blockers), then `0` after cleanup |
| **3. `watch` hysteresis** | PASS | 22 JSONL events in 20 s (`--psi-metric some --restore-on-exit`): 1 `init` (`6 us`), 2 `relax` (`3-14 us`), 6 `tighten` (`8-13 us` under `psi_some_avg10` up to `7.57`), 8 `cooldown` skips, 4 `hold` ticks at `256 MiB`, and 1 `restore` (`6 us` back to `4 GiB`) |

<details>
<summary>Raw output details from <code>results/proof.json</code></summary>

- **MicroVMs**: `prove-hot-1` (`mch_3c025bb590fd404f9f02`), `prove-hot-2` (`mch_4ec15942afdbfa23d792`), `prove-cold-1` (`mch_f60fd8fe37097d185708`), `prove-cold-2` (`mch_21580bbb12950c4b816e`), `prove-sib-1` (`mch_cc8ed6e7720200d3c780`).
- **Proof 1**: VMM PIDs stayed identical (`18909`, `19370`, `19411`, `19453`, `19496`, `4763`). Heartbeats advanced `prove-hot-1: 7 -> 16` and `prove-hot-2: 4 -> 11`. `put_away` moved `0 B -> 1,317,011,456 B (1.23 GiB) -> 2,159,558,656 B (2.01 GiB) -> 2,148,851,712 B (2.00 GiB)`. Latencies: `[13, 3, 9]` us (median `9 us`, max `13 us`).
- **Proof 2**: Point `pnt_eec761e2e120bcd4c025`. Shared layer `mch_f60fd8fe37097d185708.18f4cf4556a0a08c` held `735,846,400 B` across `region-46` and `region-48`. Unique bytes = `1,967,476,736 B`. Kernel `in_memory + put_away` = `261,328,896 + 2,441,994,240 = 2,703,323,136 B` (`0 B` delta across 6 layers, 5/5 regions). `audit --drain-check` exited `2` with 9 blockers, then `0` (`drain_ready: true`, 0 blockers, 0 regions, 0 B put away) after cleanup.
- **Proof 3**: Synced `768 MiB` at startup (`init`, `6 us`), executed 2 idle `relax` steps `768 -> 896 -> 1024 MiB` (`3, 14 us`), then bounded cgroup memory reclaim raised `psi_some_avg10` up to `7.57`, triggering 6 live `tighten` steps `1024 -> 256 MiB` (`8-13 us`), interleaved with 8 `cooldown` skips and 4 `hold` ticks at `256 MiB`, and restored `4 GiB` on exit (`restore`, `6 us`).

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
