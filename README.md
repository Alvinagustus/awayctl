# awayctl

**Tune Virtax's memory ceiling in microseconds, and isolate latency-critical microVMs from noisy-neighbor eviction.**

A Virtax worker with `put_away` pages cold microVM memory to local SSD once RAM crosses `keep`. Normally, changing `keep` means editing `cluster.toml` and restarting `virtax-worker`, which drains the host, and every microVM competes in the same blind eviction sweep. With `awayctl`, `awayctl keep 256MiB` passes the active backing-file path straight to `/dev/virtax-control` to update `keep` and kick eviction in **95 us** (median **572 us** across all three Proof 1 calls) while every microVM stays on the same VMM PID. Load our additive ABI v2-compatible `virtax_host.ko` patch (rebased on Virtax **`v0.1.25`**, verified under live **KASAN + lockdep** in QEMU+KVM) and `awayctl` enforces per-region eviction tiers (`bulk`, `normal`, `high`, `pinned`) with live kernel thrash telemetry. Across **6 order-swapped paired A/B trials** (`3 stock-first`, `3 patched-first`), pinning a latency-critical VM cuts median p99 latency under noisy-neighbor pressure from **4,027.76 us** down to **1.48 us** (median **2,755x** speedup, worst-case **1,746x**, **0 B** evicted in 6/6 pairs) while the bulk noisy neighbor streams a median **1,416.9 MiB** through batched SSD eviction (**30.59 pages/pass**).

![Human-mode CLI output of awayctl keep 256MiB and awayctl top captured live on Virtax 0.1.21](docs/assets/terminal-keep-top.png)

<sub>Rendered from verbatim human-mode stdout captured live on <code>full-fern</code> (Virtax 0.1.21, Linux 6.18.0-boxd6, matching the demo video session): <code>awayctl keep 256MiB</code> updates the kernel ceiling in 10 us with the full <code>cluster.toml</code> snippet, and <code>awayctl top</code> reconciles 5 regions and 6 deduplicated layers to 0 B delta against <code>HELD(12)</code>. Separate automated <code>--json</code> benchmark figures are in [results/proof.json](results/proof.json) and [results/proof_ab_kernel.json](results/proof_ab_kernel.json).</sub>

**Demo video (2:43):** [Watch on YouTube](https://youtu.be/9EreEbWb7mw)

**Interactive replay:** [Explore the recorded kernel results](https://alvinagustus.github.io/awayctl/)

> **Note:** The demo video was recorded prior to the `BULK` batching fix (`607d656`) and the `v0.1.25` rebase + 6-pair order-swapped trials + KASAN/lockdep verification. The tables below, [results/proof_ab_paired.json](results/proof_ab_paired.json), [results/proof_ab_kernel.json](results/proof_ab_kernel.json), [results/kernel_tests.log](results/kernel_tests.log), and [results/kasan_lockdep.log](results/kasan_lockdep.log) reflect the current `HEAD` run and can be verified offline with `python3 bench/verify_proof.py`.

Built for the [virtax holiday hackathon](https://virtax.dev/hackathon/). Standalone Rust CLI, dual-mode against `virtax_host.ko` (`VIRTAX_ABI = 2`).

## Dual-mode architecture

`awayctl` detects kernel capabilities automatically at runtime via `AWAY_STATS(18)` (`features = 0x3`), so one binary covers both deployment modes:

| Mode | Kernel module | What works |
| :--- | :--- | :--- |
| **Stock mode (zero changes)** | Unmodified `virtax_host.ko` `0.1.21` - `0.1.25` (`VIRTAX_ABI = 2`) | `status` (`keep_source: config`), `keep`, `top`, `layers`, `audit`, `watch` (PSI + swap-room hysteresis). |
| **Patched mode (additive ABI v2)** | `virtax_host.ko` `v0.1.25` + [patches/0001-tiered-eviction-and-away-stats.patch](patches/0001-tiered-eviction-and-away-stats.patch) | Everything above, plus `pin`, `priority`, `PRIO` column in `top`, live kernel-backed `status`/`keep` (`keep_source: kernel`), `audit` `pinned_exceeds_keep` soft-ceiling warning, and `watch --thrash-high <pages/s>` driven by live `pages_brought_in` deltas. |

The patch preserves `VIRTAX_ABI = 2`, so stock `virtax-worker` and `virtax-storage` binaries run with zero recompilation. It adds two ioctls (`REGION_PRIORITY = 17` and `AWAY_STATS = 18`) and four safety invariants inside `Away.zig`:

1. **CoW-safe max-priority inheritance**: `effectivePriority(layer)` computes the maximum priority across all regions sharing a frozen layer under the existing `kernel.lock`. Unattached layers (`count == 0`) default to `bulk`; widely shared layers (`count > most_sharing`) are treated as non-evictable `pinned`.
2. **Tiered clock sweep with 1-wrap short-circuit**: Eviction sweeps `bulk -> normal -> high` and skips `pinned`, breaking out after a single wrap when a tier is empty so hot pinned memory never stalls reclaim.
3. **`.all_pinned` soft-ceiling anti-deadlock**: When pinned memory exceeds `keep`, `makeRoom()`, `virtax_away_work()`, and `roomWithin()` return/handle `.all_pinned` cleanly instead of deadlocking or hitting 2000 ms stalls.
4. **Lock-free monotonic atomic telemetry**: Fault, eviction, bring-in, and per-tier pass counters (`pages_evicted`, `pages_brought_in`, `bring_faults`, `evict_skips_pinned`, `evict_passes_bulk`, `evict_passes_normal`, `evict_passes_high`) are updated with lock-free monotonic atomics and exposed via `AWAY_STATS(18)`.

## Core capabilities

- **Zero-drain live `keep` (`keep`)**: Hits `Away.zig`'s same-path fast path (`@atomicStore` + `kernel.away.kick()`), updating the ceiling even while gigabytes are actively swapped out (`95 us`, `572 us`, and `3720 us` in [results/proof.json](results/proof.json)). Rejects `keep < 4096 B` (which `virtax_host.ko` truncates to 0 pages) unless `--allow-zero` is passed, parses `K`/`M`/`G`/`T` as binary IEC units matching Virtax (`4G` = 4 GiB), and accepts both integer bytes and size strings (`"512MiB"`, `"4GiB"`) in `worker.toml`.
- **Per-region eviction tiers (`pin`, `priority`)**: Sets or queries `bulk`, `normal`, `high`, `pinned`, or `query` on either a kernel region name (`region-1`) or a Virtax machine ID (`mch_*`, auto-resolved via `held.json`). `awayctl pin <mch_* | region-*>` is a shorthand alias for `awayctl priority <target> pinned`.
- **Per-VM and shared snapshot accounting (`top`, `layers`)**: `vx node get` only reports host-wide totals. `awayctl` joins `REGIONS(16)` and `HOLDS(8)` with `/var/lib/virtax/worker/held.json` (`own` + `under[]`) to separate private per-VM bytes from shared frozen `Point` layers, reconciling to **0 B** delta against `HELD(12)`. On patched kernels, `top` adds a `PRIO` column showing each region's active eviction tier.
- **Pre-upgrade drain gate (`audit --drain-check`)**: Matches `virtax-install up`'s module-swap gate (`put_away == 0`, `regions == 0`, `layers == 0`). Lists every active region, swapped page holder, orphan region, and deep layer chain, exiting `2` when blocked and `0` when clean. On patched kernels, `audit` also emits a `pinned_exceeds_keep` soft-ceiling warning when pinned memory exceeds the live `keep` target.
- **Bounded auto-tuning (`watch`)**: Seeds its starting ceiling from live kernel `keep` (`AWAY_STATS(18)`) when available or falls back to `worker.toml` / `--initial-keep`. Reads `/proc/pressure/memory` (PSI), `HELD(12)` swap room, and (on patched kernels) live `pages_brought_in` deltas for `--thrash-high <pages/s>` upward relaxation. Steps `keep` inside `--min-keep`/`--max-keep` bounds with deadband and cooldown timers, and optionally restores the prior ceiling on exit (`--restore-on-exit`).

## Guardrails

Touching a live hypervisor kernel module requires strict guardrails. `awayctl` enforces four of them by design:

- **Exact backing-file path & `NO_LIMIT` semantics**: `Away.zig` checks byte-for-byte path equality on `PUT_AWAY(11)`. Passing a mismatched path while idle silently reopens the file; passing an empty path disables `put_away` only when `keep` is `u64::MAX` (`no_limit`). `awayctl` reads `[own.put_away].file` directly from `/etc/virtax/worker.toml` by default, rejects `--disable` if combined with `<size>` or `--backing-file`, sends `u64::MAX` on `--disable`, and renders `u64::MAX` responses as `unlimited` (`null` in JSON).
- **`WRITTEN(6)` is never compiled in**: Virtax's `WRITTEN(6)` (`0x7806`) ioctl clears dirty marks and write-protects pages, which breaks live migration. It is completely absent from `awayctl-sys` and guarded by a unit test.
- **No silent truncation on large layers**: Live testing showed `HOLDS(8)` returns `-ENOSPC` while copying the exact required run count into `req.count`. `awayctl-sys` resizes the `AbiPages` buffer directly to `req.count` on the first retry (with a 4x fallback up to 1,048,576 entries) and queries `REGIONS(16)` in 4,096-entry pages (matching `control.zig`'s `most_listed = 4096`).
- **Compile-time ABI layout checks**: Every `#[repr(C)]` struct carries `size_of` assertions matching `/usr/src/virtax-host-0.1.21/host.c` and the patched ABI v2 header, and page-to-byte conversion (`AbiListed.held` / `away` in 4 KiB pages vs `HELD` / `HOLDS` / `PUT_AWAY` / `AWAY_STATS` in bytes) is isolated inside `awayctl-sys`.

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
(stock or patched                |               (some / full PSI)
 virtax_host.ko, ABI 2)          +--> /etc/virtax/worker.toml
  HOLDS(8)                       |      (exact backing-file path)
  PUT_AWAY(11)                   +--> /var/lib/virtax/worker/held.json
  HELD(12)                              (region -> own + under[] stack)
  REGIONS(16)
  REGION_PRIORITY(17)*  (*patched)
  AWAY_STATS(18)*       (*patched)
```

| ioctl | Code | Struct Size | Units | Mode | Purpose |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `HOLDS(8)` | `0xC060_7808` | 96 B (`AbiHolds`), 16 B (`AbiPages`) | bytes | Stock + Patched | Physical page runs held by a named layer |
| `PUT_AWAY(11)` | `0xD020_780B` | 4128 B (`AbiPutAway`) | bytes | Stock + Patched | Backing-file path and live `keep` ceiling |
| `HELD(12)` | `0xC028_780C` | 40 B (`AbiHeld`) | bytes | Stock + Patched | Node-wide `in_memory`, `put_away`, `room`, and counts |
| `REGIONS(16)` | `0xC028_7810` | 40 B (`AbiRegions`), 224 B (`AbiListed`) | `size`: B; `held`/`away`: 4 KiB pages | Stock + Patched | Paginated list of active kernel regions |
| `REGION_PRIORITY(17)` | `0xC050_7811` | 80 B (`AbiRegionPriority`) | enum (`0..=3`, `u32::MAX`) | Patched (`features = 0x3`) | Set or query per-region eviction tier |
| `AWAY_STATS(18)` | `0xC068_7812` | 104 B (`AbiAwayStats`) | bytes + monotonic page/event counters | Patched (`features = 0x3`) | Live `keep_bytes`, memory totals, thrash & tier counters |

```text
.
├── Cargo.toml
├── .github/workflows/ci.yml              # check, patch-verify (v0.1.25 + verify_proof.py), kernel-live (ubuntu-26.04 insmod + 7 tests)
├── crates/
│   ├── awayctl-sys/                      # ABI 2 ioctl client, layout assertions, MockControl
│   └── awayctl/                          # CLI, held.json CoW attribution, priority/pin, drain audit, watch loop
├── patches/
│   ├── README.md                         # Patch build, live swap, integration test, and rollback guide (v0.1.25)
│   └── 0001-tiered-eviction-and-away-stats.patch
├── bench/
│   ├── prove.sh                          # Automated 3-proof live harness (stock ABI v2)
│   ├── prove_noisy_neighbor.sh           # Single-pair A/B noisy-neighbor harness (supports ORDER=stock_first|patched_first)
│   ├── prove_ab_paired.sh                # 6-pair order-swapped A/B harness (3 stock-first + 3 patched-first)
│   └── verify_proof.py                   # Zero-dependency Python 3 offline verifier for all 5 proof artifacts
├── docs/assets/                          # Rendered human-mode CLI captures from the live demo session
├── results/
    ├── kasan_lockdep.log                 # Raw QEMU+KVM serial log (Linux 6.18.0-boxd-debug, KASAN+lockdep, 7/7 pass, 0 splats)
    ├── kernel_tests.log                  # Raw output of 7 live kernel integration tests on v0.1.25
    ├── proof.json                        # Raw JSON output from bench/prove.sh
    ├── proof_ab_kernel.json              # Reference single-pair A/B JSON (v0.1.25)
    └── proof_ab_paired.json              # Full 6-pair order-swapped A/B dataset & aggregate summary (v0.1.25)
```

## Install & quick start

### Prerequisites

- A Linux x86-64 Virtax worker with `/dev/virtax-control` and host module ABI 2 or later (`cat /sys/module/virtax_host/parameters/abi`)
- `put_away` configured on the worker (`/etc/virtax/worker.toml`)
- `sudo` / root access (required to open `/dev/virtax-control`)
- Rust toolchain (edition 2021; `cargo` + `rustc`)
- Optional for patched mode: kernel headers matching `uname -r` and `zig 0.17.1` (see [patches/README.md](patches/README.md))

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

# 2. Check node-wide memory, live keep (kernel or config source), and PSI
sudo awayctl status --json

# 3. Inspect per-VM RAM vs SSD swap, PRIO tier (when patched), and shared Point layers
sudo awayctl top --sort total
sudo awayctl layers --shared-only

# 4. Pre-flight check before upgrading virtax_host.ko (exit 0 = clean, 2 = blockers)
sudo awayctl audit --drain-check --warn-layers 8

# 5. Adjust the live keep ceiling without draining the worker or restarting VMs
sudo awayctl keep 256MiB

# 6. Pin a latency-critical VM and demote a noisy neighbor (patched virtax_host.ko)
sudo awayctl pin mch_1b50c4694a58c7c64dac
sudo awayctl priority mch_2736431bd92c242f6ba6 bulk
sudo awayctl priority region-1 query

# 7. Run closed-loop PSI, swap-room, and optional thrash hysteresis (dry-run first)
sudo awayctl watch \
  --min-keep 256MiB --max-keep 4GiB --initial-keep 768MiB \
  --step 128MiB --psi-high 5.0 --psi-low 0.5 \
  --thrash-high 500 \
  --min-room 256MiB --cooldown 2 --interval 1 --dry-run --json
```

### Build & load the additive `virtax_host.ko` patch (optional)

Follow [patches/README.md](patches/README.md) to apply `patches/0001-tiered-eviction-and-away-stats.patch` onto `boxd-sh/virtax` tag `v0.1.25`, run the 24 module lib tests and 7 live kernel integration tests, swap the module safely after `awayctl audit --drain-check`, and roll back cleanly at any time.

### Run tests, offline verification & CI

```bash
cargo test --workspace
python3 bench/verify_proof.py
```

Test coverage across the workspace and kernel patch:

- **69 Rust workspace tests** (`46` unit + `5` adversarial in `awayctl`; `13` unit + `5` adversarial in `awayctl-sys`) running offline against `MockControl`: ABI struct sizes, ioctl constants, `WRITTEN(6)` ban, pagination deduplication, `-ENOSPC` direct `req.count` resize and fallback, CoW attribution math (including `-ENOENT` vanished-layer degradation), integer and string size parsing in `worker.toml`, `--disable` (`NO_LIMIT`) and sub-page `< 4 KiB` guards, `priority`/`pin` machine ID resolution, `audit` exit codes and `pinned_exceeds_keep`, PSI validation, and `watch` 4 KiB page-alignment + hysteresis + `--thrash-high`.
- **24 kernel module lib tests** (`worker/kernel` `cargo test --lib`) verifying ELF ioctl signatures, externs, stack frames, and struct sizes.
- **7 live kernel integration tests** (`worker/kernel/tests/memory/away.rs`, raw log in [results/kernel_tests.log](results/kernel_tests.log)) run as root against the loaded patched `v0.1.25` module: `bulk_evicts_before_normal_and_high`, `pinned_region_never_evicts`, `cow_shared_layer_inherits_max_priority`, `all_pinned_exceeding_keep_does_not_deadlock`, `away_stats_matches_live_keep_and_thrash_counters`, `region_priority_invalid_args_rejected`, and `bulk_eviction_batches_contiguous_runs_under_pinned_soft_ceiling` (`56.94 pages/pass`).
- **KASAN + lockdep KVM verification** ([results/kasan_lockdep.log](results/kasan_lockdep.log)): Built Linux `6.18.0-boxd-debug` with `CONFIG_KASAN`, `CONFIG_KASAN_GENERIC`, `CONFIG_KASAN_INLINE`, `CONFIG_PROVE_LOCKING`, `CONFIG_DEBUG_ATOMIC_SLEEP`, `CONFIG_DEBUG_VM`, and `CONFIG_DEBUG_LIST`; linked patched `virtax_host.ko` (`14` `__asan_*` + `5` lockdep symbols verified via `nm -u`); booted in QEMU+KVM and ran all **7/7** custom `away::` integration tests + clean `rmmod` with **0 KASAN reports, 0 lockdep splats, and 0 BUG/Oops/WARNING** entries.
- **Offline evidence verifier** (`python3 bench/verify_proof.py`): Zero-dependency Python 3 script that recomputes all paired medians/ratios, checks order balance (`3 stock_first`, `3 patched_first`), asserts `0 B` VM-A eviction and `>= 8.0 pages/pass` bulk batching across all 6 pairs, and verifies `results/proof.json`, `results/proof_ab_kernel.json`, `results/proof_ab_paired.json`, `results/kernel_tests.log`, and `results/kasan_lockdep.log`.
- **GitHub Actions CI** ([.github/workflows/ci.yml](.github/workflows/ci.yml)): `check` (`rustfmt`, `clippy -D warnings`, `cargo test --workspace`, `cargo build --release`), `patch-verify` (shallow-clones `boxd-sh/virtax` `v0.1.25`, runs `git apply --check` + `git apply` + `git diff --check`, and runs `python3 bench/verify_proof.py`), and `kernel-live` (on `ubuntu-26.04`: builds patched `v0.1.25` `virtax_host.ko` with `zig 0.17.1`, runs the 24 module ELF tests, loads the module via `sudo insmod`, executes all 7 live kernel integration tests plus live `awayctl status`/`audit --drain-check`, and verifies `dmesg` is clean).

## Commands

Every subcommand supports `--json`. Live runs require `sudo` because `/dev/virtax-control` is root-only.

| Command | Mode | What it does |
| :--- | :--- | :--- |
| `status` | Stock + Patched | Host-wide `HELD(12)` counters, `worker.toml` `put_away` config, `keep_source` (`kernel` or `config`), `AWAY_STATS(18)` telemetry when available, and `/proc/pressure/memory` PSI. |
| `top` | Stock + Patched | Per-VM and per-region RAM (`held`), SSD (`away`), unique bytes, shared CoW bytes, proportional share reconciled against `HELD(12)`, and `PRIO` column when patched. |
| `layers` | Stock + Patched | Deduplicated `HOLDS(8)` physical runs per layer, cross-region `refcount`, and `shared` vs `unique` classification. |
| `audit` | Stock + Patched | Checks active live regions, active swap holders, global `put_away > 0`, orphan regions/layers, deep layer chains, and (when patched) `pinned_exceeds_keep`. With `--drain-check`, exits `2` on blockers and `0` only when `put_away == 0 && regions == 0 && layers == 0`. |
| `keep <size>` | Stock + Patched | Atomically updates live `keep` via same-path `PUT_AWAY(11)` and prints the matching `cluster.toml` snippet. Refuses `< 4 KiB` unless `--allow-zero` is passed; use `--disable` to pass an empty path + `NO_LIMIT` (`u64::MAX`). |
| `priority <target> <tier>` | Patched | Sets or queries a region's eviction tier (`bulk`, `normal`, `high`, `pinned`, or `query`). Accepts either `region-*` or `mch_*` (auto-resolved via `held.json`). |
| `pin <target>` | Patched | Shorthand alias for `awayctl priority <target> pinned`. |
| `watch` | Stock + Patched | Closed-loop PSI + swap-room hysteresis controller (`--min-keep`, `--max-keep`, `--initial-keep`, `--step`, `--psi-metric full\|some`, `--psi-high`, `--psi-low`, `--thrash-high`, `--min-room`, `--cooldown`, `--restore-on-exit`, `--dry-run`, `--log-file`). |

## Live proof

### Paired order-swapped A/B noisy-neighbor isolation (`results/proof_ab_paired.json`)

![Human-mode CLI output of awayctl pin, priority bulk, top PRIO column, and kernel-backed status captured live on Virtax 0.1.21](docs/assets/terminal-priority.png)

<sub>Rendered from verbatim human-mode stdout captured live on <code>full-fern</code> with the patched <code>virtax_host.ko</code> loaded (<code>features=0x3</code>, <code>keep src: kernel</code>): <code>awayctl pin</code> and <code>awayctl priority ... bulk</code> auto-resolving <code>mch_*</code> IDs via <code>held.json</code>, <code>awayctl top</code> displaying the live <code>PRIO</code> column with <code>delta=0 B</code>, and <code>awayctl status</code> reporting live kernel telemetry.</sub>

Measured live on Virtax `v0.1.25` (`6.18.0-boxd6`) by [bench/prove_ab_paired.sh](bench/prove_ab_paired.sh) across **6 alternating pairs** (`3 stock_first`, `3 patched_first`, 12 total runs) with `keep = 256 MiB`, pitting a 512 MiB latency-critical probe (**VM-A**) against a 1.5 GiB noisy neighbor (**VM-B**), with 2,000 latency samples per phase:

| Metric (6-pair aggregate, `v0.1.25`) | Stock `virtax_host.ko` (median / min - max) | Patched `virtax_host.ko` (`VM-A=pinned`, `VM-B=bulk`) |
| :--- | :--- | :--- |
| **VM-A peak evicted (`away`)** | `607.4 MiB` (`606.9 - 607.8 MiB`) | **`0 B` in 6/6 pairs** |
| **VM-A p99 latency under pressure** | `4,027.76 us` (`2,218.03 - 5,654.70 us`) | **`1.48 us` (`0.65 - 2.43 us`)** |
| **p99 latency speedup (within-pair)** | Baseline | **Median `2,755x`** (`1,746x - 6,106x`; `stock_first`: `3,124x`, `patched_first`: `1,759x`) |
| **VM-B peak evicted (`away`)** | `862.5 MiB` (`840.9 - 924.1 MiB`) | **`1,416.9 MiB` (`1,384.6 - 1,434.3 MiB`)** |
| **Bulk eviction batching (`pages / pass`)** | N/A | **`30.59 pages/pass`** (`29.47 - 31.25 pages/pass`) |
| **`dmesg_clean` / assertions** | `true` (6/6) | **`true` / `all_pairs_passed: true` (6/6, 60/60 assertions)** |

All 6/6 pairs passed every assertion (`results/proof_ab_paired.json`, plus Pair 1 saved as `results/proof_ab_kernel.json`). Verify all artifacts offline or reproduce live:

```bash
python3 bench/verify_proof.py
bash bench/prove_ab_paired.sh
```

### Stock ABI v2 proofs (`results/proof.json`)

Measured live on Virtax `0.1.21` (`full-fern`, Linux `6.18.0-boxd6`, 4 vCPU, 16 GiB RAM, 4 GiB SSD backing file) by running `bash bench/prove.sh`. The full raw output is committed in [results/proof.json](results/proof.json).

![Human-mode CLI output of awayctl watch hysteresis and live eviction captured on Virtax 0.1.21](docs/assets/terminal-watch.png)

<sub>Rendered from verbatim human-mode stdout of <code>awayctl watch --restore-on-exit</code> captured live on <code>full-fern</code> (matching the demo video session): <code>INIT</code> (9 us), <code>RELAX</code> (9 us), 6x <code>TIGHTEN</code> (7-15 us) driving live eviction from <code>in_mem=187.10 MiB</code> to <code>113.23 MiB</code> (<code>away=2.42 -> 2.49 GiB</code>), <code>HOLD</code> at 128 MiB, and <code>RESTORE</code> (8 us back to 4.00 GiB). The table below reports the separate automated <code>bench/prove.sh --json</code> run in [results/proof.json](results/proof.json).</sub>

| Proof | Result | Measured on live Virtax `0.1.21` ([results/proof.json](results/proof.json)) |
| :--- | :--- | :--- |
| **1. Zero-drain `keep`** | PASS | `95 us` (`4 GiB -> 256 MiB`), `572 us` (`128 MiB` while 1.00 GiB swapped), `3720 us` (`4 GiB` relax); median `572 us`, 0 restarts, 0 `-EBUSY`, 6/6 VMM PIDs unchanged, heartbeats advancing |
| **2. CoW attribution & drain audit** | PASS | `681.41 MiB` shared frozen Point layer (`refcount: 2`) + `1.87 GiB` unique = `2.54 GiB` (**0 B** delta vs `HELD(12)`, 0 region drift); `audit --drain-check` exited `2` (11 blockers), then `0` after cleanup |
| **3. `watch` hysteresis & eviction** | PASS | 25 JSONL events in 24 s (`--min-keep 128MiB --psi-metric some --restore-on-exit`): 1 `init` (`7 us`), 1 `relax` (`7 us`), 6 `tighten` (`7-8 us`, `psi_some_avg10` up to `19.00`, evicting **156.15 MiB** to SSD as `in_memory` dropped `268.53 -> 112.45 MiB`), 8 `cooldown`, 8 `hold` at `128 MiB`, and 1 `restore` (`8 us` back to `4 GiB`) |

<details>
<summary>Raw output details from <code>results/proof.json</code></summary>

- **MicroVMs**: `prove-hot-1` (`mch_4c50ffd0fa3f052ecb8d`), `prove-hot-2` (`mch_711b6ada1335c2b704ea`), `prove-cold-1` (`mch_f3448f27ebd64666bcfd`), `prove-cold-2` (`mch_596082e2fe316fb4260c`), `prove-sib-1` (`mch_124fcc8f40cb9174cdce`).
- **Proof 1**: VMM PIDs stayed identical (`22859`, `23762`, `23804`, `23844`, `23885`, `4763`). Heartbeats advanced `prove-hot-1: 6 -> 15` and `prove-hot-2: 3 -> 12`. `put_away` moved `0 B -> 1,077,936,128 B (1.00 GiB) -> 1,933,574,144 B (1.80 GiB) -> 1,881,812,992 B (1.75 GiB)`. Latencies: `[95, 572, 3720]` us (median `572 us`, max `3720 us`).
- **Proof 2**: Point `pnt_97fdbee59b419fedf5ea`. Shared layer `mch_f3448f27ebd64666bcfd.18f4f3802f153d71` held `714,514,432 B` (`681.41 MiB`) across `region-57` and `region-59`. Unique bytes = `2,012,971,008 B`. Kernel `in_memory + put_away` = `254,607,360 + 2,472,878,080 = 2,727,485,440 B` (`0 B` delta across 6 layers, 5/5 regions). `audit --drain-check` exited `2` with 11 blockers, then `0` (`drain_ready: true`, 0 blockers, 0 regions, 0 B put away) after cleanup.
- **Proof 3**: Synced `768 MiB` at startup (`init`, `7 us`), waited through cooldown, executed 1 idle `relax` `768 -> 896 MiB` (`7 us`), then bounded cgroup memory reclaim raised `psi_some_avg10` up to `19.00`, triggering 6 live `tighten` steps `896 -> 128 MiB` (`7-8 us`) that dropped `in_memory` from `268.53 MiB` (`281,571,328 B`) to `112.45 MiB` (`117,915,648 B`) and increased `put_away` from `2.28 GiB` (`2,446,069,760 B`) to `2.43 GiB` (`2,609,807,360 B`, `+156.15 MiB` evicted), interleaved with 8 `cooldown` skips and 8 `hold` ticks at `128 MiB`, then restored `4 GiB` on exit (`restore`, `8 us`).

</details>

To run the stock ABI v2 proof harness yourself (requires `vx`, a running `virtax-worker`, and `VIRTAX_API_KEY`):

```bash
bash bench/prove.sh
```

`prove.sh` spins up temporary Alpine microVMs and a Point, runs Proofs 1 to 3, writes `results/proof.json`, restores `keep` to `4GiB`, removes all temporary VMs and disks, and verifies `audit --drain-check` exits `0`.

## Known limits

- **Missing kernel `keep` getter & single-writer `watch` state (stock ABI v2 only)**: Unmodified `virtax_host.ko` has no getter ioctl for the active `keep` ceiling, so on stock kernels `status` reports `keep_source: config` from `/etc/virtax/worker.toml`, and `watch` tracks its own `keep` state in memory (do not run manual `awayctl keep` updates concurrently with `watch`). **Resolved on patched `virtax_host.ko`**, where `AWAY_STATS(18)` exposes live kernel `keep_bytes` (`keep_source: kernel`).
- **Live `keep` and priority tiers are ephemeral**: `awayctl keep`, `pin`, and `priority` update kernel memory only; a `virtax-worker` restart reloads `/etc/virtax/worker.toml`. `keep` prints the matching `cluster.toml` snippet when you want to persist the ceiling.
- **Root required**: `/dev/virtax-control` is owned by `root:root` (`0600`).
- **Writeback lock contention**: Under heavy concurrent page faults or active writeback to SSD, `PUT_AWAY(11)` can wait briefly on the module lock (`572-3720 us` during active writeback in Proof 1) compared to `7-95 us` uncontended in [results/proof.json](results/proof.json).
- **Room-floor guard under near-zero swap room**: Critical low-room guards (`room < min_room / 2`) are verified by offline unit tests rather than intentionally exhausting the host's 4 GiB swap file.

## License

MIT. See [LICENSE](LICENSE).
