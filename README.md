# awayctl

**Tune Virtax's memory ceiling in microseconds, and isolate latency-critical microVMs from noisy-neighbor eviction.**

When a Virtax worker runs low on memory it moves cold pages of its microVMs to SSD, whichever VM they belong to. A noisy VM can push out the memory of the one you care about. `awayctl` lets you choose:

- **Pin a VM**: `awayctl pin <vm>` keeps its memory in RAM while the noisy ones give way. This needs the [kernel patch](patches/README.md) for Virtax `v0.1.30`.
- **Guard a VM, without the patch**: `awayctl guard <vm>` keeps its memory in RAM on the unmodified module, by reading it so that Virtax finds it in use. It costs CPU and is weaker than a pin.
- **Change the RAM limit live**: `awayctl keep 768MiB` sets Virtax's `keep` on a running host (95 us to 3.7 ms in the recorded runs), with no drain and no restart. This works on the unmodified module.

With **the same RAM on every side** (`keep = 768 MiB`, six order-swapped rounds on Virtax `v0.1.30`), this is what a noisy neighbor did to the important VM:

| | Its memory on SSD | Its p99 memory latency | Needs |
| :--- | :--- | :--- | :--- |
| Stock Virtax | 607 MiB | 2,915 us | |
| `awayctl guard` | **0 B** in 6 of 6 | 123 us | 33% of one CPU |
| `awayctl pin` | **0 B** in 6 of 6 | **2.01 us** | the kernel patch |

With Redis in the important VM and the same neighbor, it answered **921** requests a second on stock Virtax, **5,273** with `guard` and **34,848** with `pin` ([six rounds](#redis-in-the-important-vm-resultsproof_redisjson)).

The patch passes its 9 kernel tests under KASAN and lockdep. [All results](#live-proof).

![Human-mode CLI output of awayctl keep 256MiB and awayctl top captured live on Virtax 0.1.21](docs/assets/terminal-keep-top.png)

<sub>Rendered from verbatim human-mode stdout captured live on <code>full-fern</code> (Virtax 0.1.21, Linux 6.18.0-boxd6, an earlier session than the video): <code>awayctl keep 256MiB</code> updates the kernel ceiling in 10 us and prints the line for <code>cluster.toml</code> (in the form of that version; it has changed since), and <code>awayctl top</code> reconciles 5 regions and 6 deduplicated layers to 0 B delta against <code>HELD(12)</code>. Separate automated <code>--json</code> benchmark figures are in [results/proof.json](results/proof.json) and [results/proof_ab_kernel.json](results/proof_ab_kernel.json).</sub>

**Demo video (2:07):** [Watch on YouTube](https://youtu.be/lWrrefXEExc)

**Interactive replay:** [Explore the recorded kernel results](https://alvinagustus.github.io/awayctl/)

> **Note:** The video was recorded on Virtax `v0.1.25`, before the patch moved to `v0.1.30`, so its numbers differ from the ones below. It replays two runs, one on the stock module and one with the patch: [results/video_run_stock.json](results/video_run_stock.json) and [results/video_run_patched.json](results/video_run_patched.json). The `v0.1.25` patch and its six-pair results are in [commit `bd832e0`](https://github.com/Alvinagustus/awayctl/tree/bd832e0). Check the recorded proofs offline with `python3 bench/verify_proof.py`.

Built for the [virtax holiday hackathon](https://virtax.dev/hackathon/). Standalone Rust CLI, dual-mode against `virtax_host.ko` (`VIRTAX_ABI = 2`).

## What is new

This project was started during the hackathon (first commit: 26 December 2026). This is what it adds to Virtax:

- **Eviction tiers in the host module**: Virtax evicts the coldest pages of any machine. The [patch](patches/0001-tiered-eviction-and-away-stats.patch) gives each region a tier (`bulk`, `normal`, `high`, `pinned`), and a snapshot layer that machines share takes the highest of theirs. It adds two ioctls, `REGION_PRIORITY(17)` and `AWAY_STATS(18)`, 9 kernel tests and a measurement of what an eviction costs. It applies to `v0.1.30`.
- **Pins that come back with the VM**: a VM that hibernates or stops returns with another region and without its pin. `awayctl pin --save` notes the machine and `awayctl repin`, which a [systemd unit](systemd/awayctl-repin.service) can run, pins it again. `pin` also refuses what would leave no room under `keep`.
- **The `awayctl` CLI**: Changes `keep` on a running host, shows memory per machine and per shared layer, checks that a host is ready for a module swap, and tunes `keep` from memory pressure. This part runs on the unmodified module, over ioctls Virtax already has.
- **`awayctl guard`**: Protects a VM on the unmodified module. It maps the VM's memory read-only through `/dev/virtax-memory`, as the VM's own VMM does, and reads it through twice a second, so that the clock sweep finds those pages used and takes another VM's.
- **The proofs**: Scripts for the stock and patched A/B runs, the KASAN + lockdep kernel and the module builds, a verifier for the recorded results, CI that loads the patched module, and the [replay page](https://alvinagustus.github.io/awayctl/).

The put-away mechanism, its clock sweep and backing file, and `/dev/virtax-control` with its other ioctls are Virtax's own.

## Dual-mode architecture

`awayctl` detects kernel capabilities automatically at runtime via `AWAY_STATS(18)` (`features = 0x3`), so one binary covers both deployment modes:

| Mode | Kernel module | What works |
| :--- | :--- | :--- |
| **Stock mode (zero changes)** | Unmodified `virtax_host.ko` `0.1.21`, `0.1.25` and `0.1.30` tested (`VIRTAX_ABI = 2`) | `status` (`keep_source: config`), `keep`, `guard`, `top`, `layers`, `audit`, `watch` (PSI + swap-room hysteresis). |
| **Patched mode (additive ABI v2)** | `virtax_host.ko` `v0.1.30` + [patches/0001-tiered-eviction-and-away-stats.patch](patches/0001-tiered-eviction-and-away-stats.patch) | Everything above, plus `pin`, `priority`, `PRIO` column in `top`, live kernel-backed `status`/`keep` (`keep_source: kernel`), `audit` `pinned_exceeds_keep` soft-ceiling warning, and `watch --thrash-high <pages/s>` driven by live `pages_brought_in` deltas. |

The patch preserves `VIRTAX_ABI = 2`, so stock `virtax-worker` and `virtax-storage` binaries run with zero recompilation. It adds two ioctls (`REGION_PRIORITY = 17` and `AWAY_STATS = 18`) and four safety invariants inside `Away.zig`:

1. **CoW-safe max-priority inheritance**: a frozen layer takes the highest priority of the regions that share it. `rankLayers()` works that out for every layer in one walk of the regions, under the existing `kernel.lock`. A layer under no region counts as `bulk`; one under more than 256 regions counts as `pinned`.
2. **Tiered clock sweep**: Eviction sweeps `bulk -> normal -> high` and skips `pinned`. Each tier keeps its own position, and a tier is called empty only after a lap that began at the head of the layer list, so a priority change never hides pages from the sweep.
3. **Soft ceiling when only pinned pages are left**: `keep` cannot be met by evicting what is pinned, so new pages are let in over it instead of deadlocking or waiting out the 2000 ms bound. Eviction of the other tiers then runs in batches, with at most `min(keep / 4, 64 MiB)` of slack. A page that could not be written to the file does not count as pinned: `keep` holds and writers wait, as on the stock module.
4. **Lock-free monotonic atomic telemetry**: Fault, eviction, bring-in, and per-tier pass counters (`pages_evicted`, `pages_brought_in`, `bring_faults`, `evict_skips_pinned`, `evict_passes_bulk`, `evict_passes_normal`, `evict_passes_high`) are updated with lock-free monotonic atomics and exposed via `AWAY_STATS(18)`.

## Core capabilities

- **Zero-drain live `keep` (`keep`)**: Hits `Away.zig`'s same-path fast path (`@atomicStore` + `kernel.away.kick()`), updating the ceiling even while gigabytes are actively swapped out (`95 us`, `572 us`, and `3720 us` in [results/proof.json](results/proof.json)). Rejects `keep` below 8 KiB (a machine can need two pages in memory at once, so running machines may stall under less) unless `--allow-zero` is passed (the module itself refuses it too from `v0.1.28` on), parses `K`/`M`/`G`/`T` as binary IEC units matching Virtax (`4G` = 4 GiB), and accepts both integer bytes and size strings (`"512MiB"`, `"4GiB"`) in `worker.toml`.
- **Per-region eviction tiers (`pin`, `priority`)**: Sets or queries `bulk`, `normal`, `high`, `pinned`, or `query` on either a kernel region name (`region-1`) or a Virtax machine ID (`mch_*`, auto-resolved via `held.json`). `awayctl pin <mch_* | region-*>` and `awayctl priority <target> pinned` do the same.
- **A limit on pins (`pin`)**: Pinned memory never goes to SSD, so too much of it would leave the other VMs nothing. `pin` adds up the full sizes of the pinned VMs and refuses one that takes them over 90% of `keep`, unless told `--over-limit`. It counts a VM's size and not what it holds now, which for a fresh VM is next to nothing, and once more the layers of the saved point it was started from, since a pin keeps those too. A pin stops further eviction and does not fetch: what is on SSD already comes back when the VM touches it.
- **Saved pins (`pin --save`, `pins`, `repin`, `unpin`)**: The module keeps a pin with a region, and a VM gets a new region when it wakes from hibernation or starts again, as all VMs do when the host or the module restarts. A restart of the worker alone changes nothing. `pin --save` saves the machine ID in `/var/lib/awayctl/pins.json`; `repin` pins every saved VM that is here without its pin, within the same limit, and `repin --watch` does so every second. It opens `/dev/virtax-control` only while a saved VM is on the host, so it does not stand in the way of a module swap.
- **Protection on the unmodified module (`guard`)**: Virtax counts a page as used when a read of it faults, so `guard` makes such reads. Each pass takes the VM's memory from `/dev/virtax-memory`, maps it read-only, faults in the pages that `HOLDS(8)` says its layers have (`MADV_POPULATE_READ`, which answers with an error where a plain read would be killed by `SIGBUS`), and lets go of it again. Nothing is held between passes, because the module does not remove a region whose memory is taken: a guarded VM stopped as fast as one that was not. `guard` refuses memory that does not fit in `keep`, ends with an error when pages of a VM's own layer keep going to disk between passes, and ends by itself when the VM is gone.
- **Per-VM and shared snapshot accounting (`top`, `layers`)**: `vx node get` only reports host-wide totals. `awayctl` joins `REGIONS(16)` and `HOLDS(8)` with `/var/lib/virtax/worker/held.json` (`own` + `under[]`) to separate private per-VM bytes from shared frozen `Point` layers, reconciling to **0 B** delta against `HELD(12)`. On patched kernels, `top` adds a `PRIO` column showing each region's active eviction tier.
- **Pre-upgrade drain gate (`audit --drain-check`)**: Matches `virtax-install up`'s module-swap gate (`put_away == 0`, `regions == 0`, `layers == 0`). Lists every active region, swapped page holder, orphan region, and deep layer chain, exiting `2` when blocked and `0` when clean. On patched kernels, `audit` also emits a `pinned_exceeds_keep` warning when the host holds more than the live `keep` while at least one region is pinned.
- **Bounded auto-tuning (`watch`)**: Seeds its starting ceiling from live kernel `keep` (`AWAY_STATS(18)`) when available or falls back to `worker.toml` / `--initial-keep`. Reads `/proc/pressure/memory` (PSI), `HELD(12)` swap room, and (on patched kernels) live `pages_brought_in` deltas for `--thrash-high <pages/s>` upward relaxation. Steps `keep` inside `--min-keep`/`--max-keep` bounds with deadband and cooldown timers, and with `--restore-on-exit` puts back the ceiling it found, an unlimited one included, whether it ends by signal, by an error, or because the reader of its output went away.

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
/dev/virtax-memory (guard)       |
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
| `TAKE(1)` on `/dev/virtax-memory` | `0xC050_7801` | 80 B (`AbiTake`) | bytes | Stock + Patched | Takes a VM's memory to map it read-only (`guard`) |
| `REGION_PRIORITY(17)` | `0xC050_7811` | 80 B (`AbiRegionPriority`) | enum (`0..=3`, `u32::MAX`) | Patched (`features = 0x3`) | Set or query per-region eviction tier |
| `AWAY_STATS(18)` | `0xC068_7812` | 104 B (`AbiAwayStats`) | bytes + monotonic page/event counters | Patched (`features = 0x3`) | Live `keep_bytes`, memory totals, thrash & tier counters |

```text
.
├── Cargo.toml
├── .github/workflows/ci.yml              # check, patch-verify (v0.1.30 + verify_proof.py), kernel-live (ubuntu-26.04 insmod + kernel tests)
├── crates/
│   ├── awayctl-sys/                      # ABI 2 ioctl client, layout assertions, MockControl
│   └── awayctl/                          # CLI, held.json CoW attribution, priority/pin, saved pins, guard, drain audit, watch loop
├── systemd/awayctl-repin.service         # Keeps saved pins in force
├── patches/
│   ├── README.md                         # Patch build, live swap, integration test, and rollback guide (v0.1.30)
│   └── 0001-tiered-eviction-and-away-stats.patch
├── bench/
│   ├── prove.sh                          # Automated 3-proof live harness (stock ABI v2)
│   ├── build_modules.sh                  # Builds the stock and the patched module from one virtax release, with a manifest
│   ├── build_debug_kernel.sh             # Builds the KASAN + lockdep kernel
│   ├── kasan_lockdep.sh                  # Boots the patched module in it under QEMU+KVM and runs the kernel tests
│   ├── kernel_tests.sh, kernel_tests.txt # Runs the listed kernel tests on the loaded module (CI uses it too)
│   ├── prove_noisy_neighbor.sh           # Single-pair A/B noisy-neighbor harness (ORDER=stock_first|patched_first; GUARD_MS adds the guard arm)
│   ├── prove_ab_paired.sh                # 6-pair order-swapped A/B harness (3 stock-first + 3 patched-first)
│   ├── redis_probe.sh                    # The Redis load that WORKLOAD=redis runs in the important VM
│   ├── prove_repin.sh                    # What a pin lives through, without and with `repin`
│   └── verify_proof.py                   # Zero-dependency Python 3 offline verifier for the proof artifacts
├── docs/assets/                          # Rendered human-mode CLI captures from the live demo session
├── results/
    ├── kasan_lockdep.log                 # Raw QEMU+KVM serial log (Linux 6.18.0-boxd-debug, KASAN+lockdep, 9/9 pass, 0 splats)
    ├── kernel_tests.log                  # Raw output of 9 live kernel integration tests on v0.1.30
    ├── virtax_suite.log                 # Virtax's own memory suite, stock and patched, test by test
    ├── eviction_cost.log                # What an eviction costs with 0, 64 and 256 other regions, stock and patched
    ├── video_run_stock.json, video_run_patched.json # The two runs the demo video replays
    ├── proof.json                        # Raw JSON output from bench/prove.sh
    ├── proof_ab_equal_ram.json          # 6 pairs with keep = 768 MiB, where every host holds the same RAM: stock, guard and pin
    ├── proof_redis.json                  # The same three arms with Redis in the important VM
    ├── repin.json                        # Worker restart, hibernate, stop and module reload, without and with `repin`
    ├── reboot.log                        # The same for one reboot of the host
    ├── proof_ab_kernel.json              # Reference single-pair A/B JSON (v0.1.30)
    ├── proof_ab_paired.json              # Full 6-pair order-swapped A/B dataset & aggregate summary (v0.1.30)
    └── proof_ab_*_worker_0.1.21.json     # The two A/B sets again on another server, whose worker is 0.1.21
```

## Install & quick start

### Prerequisites

- A Linux x86-64 Virtax worker with `/dev/virtax-control` and host module ABI 2 or later (`cat /sys/module/virtax_host/parameters/abi`)
- `put_away` configured on the worker (`/etc/virtax/worker.toml`)
- `sudo` / root access (required to open `/dev/virtax-control`)
- Rust 1.89 or later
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

# Save the pin too, and have it set again whenever the VM comes back
sudo awayctl pin mch_1b50c4694a58c7c64dac --save
sudo cp systemd/awayctl-repin.service /etc/systemd/system/
sudo systemctl enable --now awayctl-repin

# 7. Keep a VM in RAM on the unmodified module, until Ctrl-C or until the VM is gone
sudo awayctl guard mch_1b50c4694a58c7c64dac

# 8. Run closed-loop PSI, swap-room, and optional thrash hysteresis (dry-run first)
sudo awayctl watch \
  --min-keep 256MiB --max-keep 4GiB --initial-keep 768MiB \
  --step 128MiB --psi-high 5.0 --psi-low 0.5 \
  --thrash-high 500 \
  --min-room 256MiB --cooldown 2 --interval 1 --dry-run --json
```

### Build & load the additive `virtax_host.ko` patch (optional)

Follow [patches/README.md](patches/README.md) to apply `patches/0001-tiered-eviction-and-away-stats.patch` onto `boxd-sh/virtax` tag `v0.1.30`, run the 24 module lib tests and 9 live kernel integration tests, swap the module safely after `awayctl audit --drain-check`, and roll back cleanly at any time.

### Run tests, offline verification & CI

```bash
cargo test --workspace
python3 bench/verify_proof.py
```

Test coverage across the workspace and kernel patch:

- **97 Rust workspace tests** (`73` unit + `4` adversarial in `awayctl`; `15` unit + `5` adversarial in `awayctl-sys`) running offline against `MockControl`: ABI struct sizes, ioctl constants, `WRITTEN(6)` ban, pagination deduplication, `-ENOSPC` direct `req.count` resize and fallback, CoW attribution math (including a layer that vanishes meanwhile), integer and string size parsing in `worker.toml`, `--disable` (`NO_LIMIT`) and `< 8 KiB` guards, `priority`/`pin` machine ID resolution, `audit` exit codes and `pinned_exceeds_keep`, PSI validation, `watch` 4 KiB page-alignment + hysteresis + `--thrash-high`, `--restore-on-exit` with an unlimited ceiling and a closed output pipe, `guard` against a VM that is gone, does not fit or keeps losing pages, and saved pins against a broken file, 16 saves at once, a missing module and a VM with a new region.
- **24 kernel module lib tests** (`worker/kernel` `cargo test --lib`) verifying ELF ioctl signatures, externs, stack frames, and struct sizes.
- **9 live kernel integration tests** (`worker/kernel/tests/memory/away.rs`, raw log in [results/kernel_tests.log](results/kernel_tests.log)) run as root against the loaded patched `v0.1.30` module: `bulk_evicts_before_normal_and_high`, `pinned_region_never_evicts`, `cow_shared_layer_inherits_max_priority`, `all_pinned_exceeding_keep_does_not_deadlock`, `away_stats_matches_live_keep_and_thrash_counters`, `region_priority_invalid_args_rejected`, `bulk_eviction_batches_contiguous_runs_under_pinned_soft_ceiling` (`56.94 pages/pass`), `a_lower_keep_is_enforced_after_priorities_change`, and `keep_holds_with_a_pinned_region_when_the_file_takes_no_more_pages`.
- **Virtax's own memory suite** ([results/virtax_suite.log](results/virtax_suite.log)): upstream's `worker/kernel/tests/memory` has 135 tests, and no result differs between the unpatched `v0.1.30` module and the patched one. **132** ran and passed on both. Two more are helpers that other tests start in a second process, and one, `reading::a_running_machines_memory_is_read_through_the_module_and_through_a_mapping`, was **not exercised**: it needs a running machine named to it, and without one returns at once and reports `ok`.
- **KASAN + lockdep KVM verification** ([results/kasan_lockdep.log](results/kasan_lockdep.log)): [bench/build_debug_kernel.sh](bench/build_debug_kernel.sh) builds Linux `6.18.0-boxd-debug` and [bench/kasan_lockdep.sh](bench/kasan_lockdep.sh) boots it in QEMU+KVM and runs the **9** kernel tests and `rmmod`, with **0** KASAN reports, lockdep splats or `BUG`/`WARNING` lines. The log shows the kernel's own config (`CONFIG_KASAN`, `CONFIG_PROVE_LOCKING` and the rest) and that the module was built with both. This build alone has a larger stack-frame limit, because KASAN's redzones take upstream functions over the usual 1024 bytes too.
- **Offline evidence verifier** (`python3 bench/verify_proof.py`): Zero-dependency Python 3 script that recomputes all paired medians/ratios, checks order balance (`3 stock_first`, `3 patched_first`), asserts `0 B` VM-A eviction and `>= 8.0 pages/pass` bulk batching across all 6 pairs, and verifies `results/proof.json`, `results/proof_ab_kernel.json`, `results/proof_ab_paired.json`, `results/proof_ab_equal_ram.json` (and that both hosts held the same RAM there), `results/proof_redis.json`, `results/repin.json`, `results/kernel_tests.log`, and `results/kasan_lockdep.log`.
- **GitHub Actions CI** ([.github/workflows/ci.yml](.github/workflows/ci.yml)): `check` (`rustfmt`, `clippy -D warnings`, `cargo test --workspace`, `cargo build --release`), `patch-verify` (shallow-clones `boxd-sh/virtax` `v0.1.30`, runs `git apply --check` + `git apply` + `git diff --check`, and runs `python3 bench/verify_proof.py`), and `kernel-live` (on `ubuntu-26.04`: builds patched `v0.1.30` `virtax_host.ko` with `zig 0.17.1`, runs the 24 module ELF tests, loads the module via `sudo insmod`, executes all 9 live kernel integration tests plus live `awayctl status`/`audit --drain-check`, and fails on any `BUG:`, `WARNING:` or oops in `dmesg`).

## Commands

Every subcommand supports `--json`. Live runs require `sudo` because `/dev/virtax-control` is root-only.

| Command | Mode | What it does |
| :--- | :--- | :--- |
| `status` | Stock + Patched | Host-wide `HELD(12)` counters, `worker.toml` `put_away` config, `keep_source` (`kernel` or `config`), `AWAY_STATS(18)` telemetry when available, and `/proc/pressure/memory` PSI. |
| `top` | Stock + Patched | Per-VM and per-region RAM (`held`), SSD (`away`), unique bytes, shared CoW bytes, proportional share reconciled against `HELD(12)`, and `PRIO` column when patched. |
| `layers` | Stock + Patched | Deduplicated `HOLDS(8)` physical runs per layer, cross-region `refcount`, and `shared` vs `unique` classification. |
| `audit` | Stock + Patched | Checks active live regions, active swap holders, global `put_away > 0`, orphan regions/layers, deep layer chains, and (when patched) `pinned_exceeds_keep`. With `--drain-check`, exits `2` on blockers and `0` only when `put_away == 0 && regions == 0 && layers == 0`. |
| `keep <size>` | Stock + Patched | Atomically updates live `keep` via same-path `PUT_AWAY(11)` and prints the matching `cluster.toml` snippet. Refuses `< 8 KiB` unless `--allow-zero` is passed, which modules from `v0.1.28` on refuse themselves; use `--disable` to pass an empty path + `NO_LIMIT` (`u64::MAX`). |
| `priority <target> <tier>` | Patched | Sets or queries a region's eviction tier (`bulk`, `normal`, `high`, `pinned`, or `query`). Accepts either `region-*` or `mch_*` (auto-resolved via `held.json`). |
| `pin <target>` | Patched | Keeps a VM's memory in RAM. Refuses more than 90% of `keep` in pinned VMs unless `--over-limit` is passed; `--save` saves the pin for `repin`. |
| `unpin <target>` | Patched | Sets the tier back to `normal` and forgets the saved pin. |
| `pins` | Patched | Lists the saved pins and whether each VM is here and pinned. |
| `repin` | Patched | Pins the saved VMs again: once, with exit code `1` if one could not be pinned, or with `--watch` until stopped. |
| `guard <target>...` | Stock + Patched | Keeps VMs' memory in RAM by reading it through every `--interval-ms` (500). `--keep` tells it the ceiling when that was changed by hand on a stock module. Runs until a signal or until the VMs are gone. |
| `watch` | Stock + Patched | Closed-loop PSI + swap-room hysteresis controller (`--min-keep`, `--max-keep`, `--initial-keep`, `--step`, `--psi-metric full\|some`, `--psi-high`, `--psi-low`, `--thrash-high`, `--min-room`, `--cooldown`, `--restore-on-exit`, `--dry-run`, `--log-file`). |

## Live proof

### Paired order-swapped A/B noisy-neighbor isolation (`results/proof_ab_paired.json`)

![Human-mode CLI output of awayctl pin, priority bulk, top PRIO column, and kernel-backed status captured live on Virtax 0.1.21](docs/assets/terminal-priority.png)

<sub>Rendered from verbatim human-mode stdout captured live on <code>full-fern</code> with the patched <code>virtax_host.ko</code> loaded (<code>features=0x3</code>, <code>keep src: kernel</code>): <code>awayctl pin</code> and <code>awayctl priority ... bulk</code> auto-resolving <code>mch_*</code> IDs via <code>held.json</code>, <code>awayctl top</code> displaying the live <code>PRIO</code> column with <code>delta=0 B</code>, and <code>awayctl status</code> reporting live kernel telemetry.</sub>

Measured live on a full Virtax `v0.1.30` install, its worker included (Linux `6.18.0-boxd8`, 4 vCPU, 16 GiB RAM), by [bench/prove_ab_paired.sh](bench/prove_ab_paired.sh) across **6 alternating pairs** (`3 stock_first`, `3 patched_first`, 12 total runs) with `keep = 256 MiB`, pitting a 512 MiB latency-critical probe (**VM-A**) against a 1.5 GiB noisy neighbor (**VM-B**), with 2,000 latency samples per phase:

| Metric (6-pair aggregate, `v0.1.30`) | Stock `virtax_host.ko` (median / min - max) | Patched `virtax_host.ko` (`VM-A=pinned`, `VM-B=bulk`) |
| :--- | :--- | :--- |
| **VM-A peak evicted (`away`)** | `607.6 MiB` (`607.2 - 607.9 MiB`) | **`0 B` in 6/6 pairs** |
| **VM-A p99 latency under pressure** | `5,105.44 us` (`739.77 - 5,848.12 us`) | `0.73 us` (`0.69 - 2.68 us`) |
| **p99 latency speedup (within-pair)** | Baseline | **Median `4,424x`** (`1,072x - 8,354x`; `stock_first`: `6,398x`, `patched_first`: `2,450x`) |
| **VM-B peak evicted (`away`)** | `1,029.8 MiB` (`932.0 - 1,068.1 MiB`) | `1,441.1 MiB` (`1,415.3 - 1,499.4 MiB`) |
| **Host memory held (`keep` is 256 MiB)** | `257.8 MiB` (`254.2 - 260.0 MiB`) | `677.4 MiB` (`672.5 - 678.0 MiB`): the cost of the pin |
| **Bulk eviction batching (`pages / pass`)** | N/A | `31.29` (`30.81 - 32.21`) |
| **`dmesg_clean` / assertions** | `true` (6/6) | **`true` / `all_pairs_passed: true` (6/6, 60/60 assertions)** |

Both modules are built by [bench/build_modules.sh](bench/build_modules.sh) from the same `v0.1.30` commit, and the harness refuses a module that its build manifest does not name. Stock latency varies with the server and the run: the same six pairs on a second server, with the `v0.1.30` module under a `0.1.21` worker, gave a stock median of 1,134.74 us against 0.79 us pinned ([results/proof_ab_paired_worker_0.1.21.json](results/proof_ab_paired_worker_0.1.21.json)). What did not vary is the pinned VM's memory: 0 B on SSD in all 12.

All 6/6 pairs passed every assertion (`results/proof_ab_paired.json`, plus Pair 1 saved as `results/proof_ab_kernel.json`). Verify all artifacts offline or reproduce live:

```bash
python3 bench/verify_proof.py

bash bench/build_modules.sh /var/tmp/awayctl-modules
MODULES_DIR=/var/tmp/awayctl-modules bash bench/prove_ab_paired.sh
```

### The same test with equal RAM, and without the patch (`results/proof_ab_equal_ram.json`)

In the test above the pinned VM does not fit under `keep`, so the patched host holds more RAM than the stock one. This run asks whether that is the whole effect. `keep` is 768 MiB, which has room for the VM, and the host ends up holding the same memory in every arm. A third arm runs `awayctl guard` on the **stock** module, a pass every 500 ms. Everything else is the same: 6 rounds, order swapped, both modules built from the `v0.1.30` commit.

| Metric (6-round aggregate, `keep = 768 MiB`) | Stock (median / min - max) | Stock + `awayctl guard` | Patched (`VM-A=pinned`, `VM-B=bulk`) |
| :--- | :--- | :--- | :--- |
| **Host memory held** | `759.2 MiB` (`750.2 - 770.6 MiB`) | `754.5 MiB` (`752.1 - 769.2 MiB`) | `762.3 MiB` (`752.0 - 768.0 MiB`) |
| **VM-A peak evicted (`away`)** | `607.0 MiB` (`605.5 - 607.3 MiB`) | **`0 B` in 6/6** | **`0 B` in 6/6** |
| **VM-A p99 latency under pressure** | `2,915.07 us` (`1,131.11 - 5,395.72 us`) | `122.73 us` (`97.38 - 196.81 us`) | `2.01 us` (`0.68 - 2.40 us`) |
| **p99 latency speedup (within-round)** | Baseline | **Median `26x`** (`10x - 33x`) | **Median `1,618x`** (`560x - 3,941x`) |
| **CPU it takes** | | `33%` of one (`33 - 34%`) for 600 MiB | None of its own |

The two `away` samples of the guarded VM are taken before and after the latency probe; between passes, `guard` itself never saw any of it put away. Without the guard arm, the same six pairs on the second server gave 3,319.06 us against 2.32 us ([results/proof_ab_equal_ram_worker_0.1.21.json](results/proof_ab_equal_ram_worker_0.1.21.json)).

VM-A is idle while the noisy VM writes, so on stock its pages are the coldest and go first. `guard` is slower than a pin because the sweep still unmaps the pages it passes, and the VM faults to reach them again, without a read from SSD. Reproduce it with the modules built above:

```bash
GUARD_MS=500 KEEP_BYTES=805306368 MODULES_DIR=/var/tmp/awayctl-modules RESULTS_DIR=/tmp/equal-ram \
  PAIRED_RESULTS_PATH=results/proof_ab_equal_ram.json bash bench/prove_ab_paired.sh
```

### Redis in the important VM (`results/proof_redis.json`)

The same three arms and the same `keep = 768 MiB`, with a real server in place of the latency probe: VM-A runs Redis 8 filled with data, and one client inside it does 2,000 `GET`s of random keys while VM-B writes. Every `GET` has to find its key. Median and range of six order-swapped rounds:

| | Requests per second | p99 | VM-A's memory on SSD |
| :--- | :--- | :--- | :--- |
| Stock Virtax | 921 (841 to 1,142) | 7,055 us (5,735 to 8,079) | 646 MiB |
| `awayctl guard` | 5,273 (4,255 to 6,494) | 539 us (391 to 815) | 0 B in 6 of 6 |
| `awayctl pin` | 34,848 (25,641 to 43,478) | 67 us (47 to 103) | 0 B in 6 of 6 |

| Round | Order | Stock req/s | p99 | Guard req/s | p99 | Pin req/s | p99 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| 1 | stock-first | 895 | 7,455 us | 6,250 | 391 us | 25,641 | 103 us |
| 2 | patched-first | 843 | 7,751 us | 4,292 | 735 us | 33,333 | 79 us |
| 3 | stock-first | 947 | 6,655 us | 4,255 | 815 us | 43,478 | 47 us |
| 4 | patched-first | 1,142 | 5,735 us | 4,630 | 623 us | 36,364 | 55 us |
| 5 | stock-first | 841 | 8,079 us | 5,917 | 455 us | 42,553 | 47 us |
| 6 | patched-first | 989 | 6,447 us | 6,494 | 423 us | 29,412 | 79 us |

At rest, before the neighbor starts, Redis answered 28,169 to 46,512 requests a second over all 18 runs. `guard` took a median of 35% of one CPU. The client is in the same VM as Redis, so this is without a network, and it is one client that waits for each answer, so it shows latency and not the most Redis can do. VM-A is a 768 MiB VM, as large as `keep`, so the harness pins it with `--over-limit`.

```bash
WORKLOAD=redis GUARD_MS=500 KEEP_BYTES=805306368 MODULES_DIR=<from build_modules.sh> \
  PAIRED_RESULTS_PATH=results/proof_redis.json RESULTS_DIR=/tmp/redis bash bench/prove_ab_paired.sh
```

### What a pin lives through (`results/repin.json`, `results/reboot.log`)

[bench/prove_repin.sh](bench/prove_repin.sh) pins a VM, lets each of these happen, and keeps looking at its tier, first without `repin` and then with `awayctl-repin.service` and a pin saved with `--save`:

| | Without `repin` | With `repin`: longest without the pin |
| :--- | :--- | :--- |
| Worker restart | stays pinned | 0 ms |
| Hibernate and wake | pin lost | 105 ms |
| Stop and start | pin lost | 962 ms |
| Module reload | pin lost | 68 ms |

A reboot of the whole host was tried once, with the patched module installed: Virtax started the VM again by itself, and it was pinned 0.7 s after the worker's last start line for it ([results/reboot.log](results/reboot.log)).

### Stock ABI v2 proofs (`results/proof.json`)

Measured live on Virtax `0.1.21` (`full-fern`, Linux `6.18.0-boxd6`, 4 vCPU, 16 GiB RAM, 4 GiB SSD backing file) by running `bash bench/prove.sh`. The full raw output is committed in [results/proof.json](results/proof.json).

![Human-mode CLI output of awayctl watch hysteresis and live eviction captured on Virtax 0.1.21](docs/assets/terminal-watch.png)

<sub>Rendered from verbatim human-mode stdout of <code>awayctl watch --restore-on-exit</code>, with the thresholds of <code>bench/prove.sh</code> in place of the defaults, captured live on <code>full-fern</code> (an earlier session than the video): <code>INIT</code> (9 us), <code>RELAX</code> (9 us), 6x <code>TIGHTEN</code> (7-15 us) driving live eviction from <code>in_mem=187.10 MiB</code> to <code>113.23 MiB</code> (<code>away=2.42 -> 2.49 GiB</code>), <code>HOLD</code> at 128 MiB, and <code>RESTORE</code> (8 us back to 4.00 GiB). The table below reports the separate automated <code>bench/prove.sh --json</code> run in [results/proof.json](results/proof.json).</sub>

| Proof | Result | Measured on live Virtax `0.1.21` ([results/proof.json](results/proof.json)) |
| :--- | :--- | :--- |
| **1. Zero-drain `keep`** | PASS | `95 us` (`4 GiB -> 256 MiB`), `572 us` (`128 MiB` while 1.00 GiB swapped), `3720 us` (`4 GiB` relax); median `572 us`, 0 restarts, 0 `-EBUSY`, 6/6 VMM PIDs unchanged, heartbeats advancing |
| **2. CoW attribution & drain audit** | PASS | `681.41 MiB` shared frozen Point layer (`refcount: 2`) + `1.87 GiB` unique = `2.54 GiB` (**0 B** delta vs `HELD(12)`, 0 region drift); `audit --drain-check` exited `2` (11 blockers), then `0` after cleanup |
| **3. `watch` hysteresis & eviction** | PASS | 25 JSONL events in 24 s (`--min-keep 128MiB --psi-metric some --restore-on-exit`): 1 `init` (`7 us`), 1 `relax` (`7 us`), 6 `tighten` (`7-8 us`, `psi_some_avg10` up to `19.00`, evicting **156.15 MiB** to SSD as `in_memory` dropped `268.53 -> 112.45 MiB`), 8 `cooldown`, 8 `hold` (6 of them at `128 MiB`), and 1 `restore` (`8 us` back to `4 GiB`) |

<details>
<summary>Raw output details from <code>results/proof.json</code></summary>

- **MicroVMs**: `prove-hot-1` (`mch_4c50ffd0fa3f052ecb8d`), `prove-hot-2` (`mch_711b6ada1335c2b704ea`), `prove-cold-1` (`mch_f3448f27ebd64666bcfd`), `prove-cold-2` (`mch_596082e2fe316fb4260c`), `prove-sib-1` (`mch_124fcc8f40cb9174cdce`).
- **Proof 1**: VMM PIDs stayed identical (`22859`, `23762`, `23804`, `23844`, `23885`, `4763`). Heartbeats advanced `prove-hot-1: 6 -> 15` and `prove-hot-2: 3 -> 12`. `put_away` moved `0 B -> 1,077,936,128 B (1.00 GiB) -> 1,933,574,144 B (1.80 GiB) -> 1,881,812,992 B (1.75 GiB)`. Latencies: `[95, 572, 3720]` us (median `572 us`, max `3720 us`).
- **Proof 2**: Point `pnt_97fdbee59b419fedf5ea`. Shared layer `mch_f3448f27ebd64666bcfd.18f4f3802f153d71` held `714,514,432 B` (`681.41 MiB`) across `region-57` and `region-59`. Unique bytes = `2,012,971,008 B`. Kernel `in_memory + put_away` = `254,607,360 + 2,472,878,080 = 2,727,485,440 B` (`0 B` delta across 6 layers, 5/5 regions). `audit --drain-check` exited `2` with 11 blockers, then `0` (`drain_ready: true`, 0 blockers, 0 regions, 0 B put away) after cleanup.
- **Proof 3**: Synced `768 MiB` at startup (`init`, `7 us`), waited through cooldown, executed 1 idle `relax` `768 -> 896 MiB` (`7 us`), then bounded cgroup memory reclaim raised `psi_some_avg10` up to `19.00`, triggering 6 live `tighten` steps `896 -> 128 MiB` (`7-8 us`) that dropped `in_memory` from `268.53 MiB` (`281,571,328 B`) to `112.45 MiB` (`117,915,648 B`) and increased `put_away` from `2.28 GiB` (`2,446,069,760 B`) to `2.43 GiB` (`2,609,807,360 B`, `+156.15 MiB` evicted), interleaved with 8 `cooldown` skips and 8 `hold` ticks (2 at `896 MiB`, 6 at `128 MiB`), then restored `4 GiB` on exit (`restore`, `8 us`).

</details>

To run the stock ABI v2 proof harness yourself (requires `vx`, a running `virtax-worker`, and `VIRTAX_API_KEY`):

```bash
bash bench/prove.sh
```

`prove.sh` spins up temporary Alpine microVMs and a Point, runs Proofs 1 to 3, writes `results/proof.json`, restores `keep` to `4GiB`, removes all temporary VMs and disks, and verifies `audit --drain-check` exits `0`.

## Known limits

- **Missing kernel `keep` getter & single-writer `watch` state (stock ABI v2 only)**: Unmodified `virtax_host.ko` has no getter ioctl for the active `keep` ceiling, so on stock kernels `status` reports `keep_source: config` from `/etc/virtax/worker.toml`, and `watch` tracks its own `keep` state in memory (do not run manual `awayctl keep` updates concurrently with `watch`). **Resolved on patched `virtax_host.ko`**, where `AWAY_STATS(18)` exposes live kernel `keep_bytes` (`keep_source: kernel`).
- **Live `keep` and priority tiers are ephemeral**: `awayctl keep`, `pin`, and `priority` update kernel memory only. A `virtax-worker` restart reloads `keep` from `/etc/virtax/worker.toml` and leaves the tiers as they are. `keep` prints the matching `put_away` line for `cluster.toml` when you want to persist the ceiling. Tiers other than a saved pin are lost with the VM's region.
- **Pinning costs host RAM**: Virtax [documents](https://docs.virtax.dev/internals/placement-and-memory#put-memory-away) `keep` as what machines may hold before pages are put away, and sizes a host as `keep` plus at least 2 GiB for its own programs. Pinned pages are the exception this patch adds: they stay in memory whatever `keep` says, so the host can hold more (measured in the A/B table above). Keep the sum of the pinned machines' memory well under `keep`, or the 2 GiB is what it eats into.
- **The cluster does not see a live change**: Placement counts the configured `keep` and put-away file, not what `awayctl keep` or `pin` set on one host. Pinned memory cannot use the file, so a worker full of pinned machines has less room than placement assumes.
- **The pin limit is checked when a pin is set**: lowering `keep` later, by hand or with `watch`, does not take pins back. `audit` warns when the host is over `keep` with pinned VMs on it.
- **`keep` can give way during a snapshot merge**: while Virtax merges snapshot layers, the sweep passes over them. If everything else in RAM is pinned at that moment, the patched module takes it that only pinned pages are left and lets new pages in over `keep`, where the stock module would make the writer wait.
- **`virtax-install up` replaces the patched module**: it compares the loaded module's source with the release's and, on a drained worker, swaps in its own.
- **`pin` is not a Virtax pin**: a [Virtax pin](https://docs.virtax.dev/concepts/pins) keeps a disk or a point on workers' disks (`vx disk pin`). `awayctl pin` keeps a running machine's memory in RAM.
- **Eviction costs more with many machines**: each eviction ranks every layer. With 256 other regions and no priority set it took 21.1 and 20.6 us a page against 17.6 and 17.3 us on stock ([results/eviction_cost.log](results/eviction_cost.log)). With 64 it took 18.6 and 18.3 against 15.7 and 17.6 us, and with none the two overlap.
- **`guard` is weaker than a pin**: the clock sweep still unmaps the pages it passes, so the VM pays a short fault to reach each one again, and under faster eviction than was measured here pages can go to disk between passes. It costs CPU for each GiB it guards, and it loads every page of the saved point a VM was started from, read or not. The module does not tell which pages of a shared layer are put away, so `guard` reads them in again but cannot report or count them. It has to be there before the pressure: started while another VM was already writing more than `keep` allows, it lost three times out of three and ended with an error.
- **A full or failing put-away file**: `keep` holds and a machine that must bring a page back or needs a new one waits until there is room, as on the stock module. That includes a pinned machine touching memory it has not used yet; the pages it already has stay in RAM.
- **A prototype for one release**: the patch is built and tested on `v0.1.30`, and a later release may need it moved again. `v0.1.27` and `v0.1.28` fixed bugs that could hand one machine's memory to another ([#3025](https://github.com/boxd-sh/virtax/issues/3025), [#2966](https://github.com/boxd-sh/virtax/issues/2966)). The module's part of those fixes is in the patched module; the worker's part is not, so a host needs a worker of `v0.1.30` too. The A/B runs above had one. All of it ran on two small servers, for minutes at a time.
- **The ABI number is unchanged**: `/sys/module/virtax_host/parameters/abi` stays `2` so the stock worker keeps running, although upstream asks that whoever adds an ioctl raises it. `awayctl` detects the additions through `AWAY_STATS(18)` instead. Upstream may give numbers 17 and 18 another meaning later.
- **Root required**: `/dev/virtax-control` is owned by `root:root` (`0600`).
- **Writeback lock contention**: Under heavy concurrent page faults or active writeback to SSD, `PUT_AWAY(11)` can wait briefly on the module lock (`572-3720 us` during active writeback in Proof 1) compared to `7-95 us` uncontended in [results/proof.json](results/proof.json).
- **Room-floor guard under near-zero swap room**: Critical low-room guards (`room < min_room / 2`) are verified by offline unit tests rather than intentionally exhausting the host's 4 GiB swap file.

## License

Everything here except the patch is MIT. See [LICENSE](LICENSE).

The patch changes files of [Virtax](https://github.com/boxd-sh/virtax), which stay under Virtax's own licenses, and the changes to them are offered under the same:

| Patched files in `worker/kernel/` | License |
| :--- | :--- |
| `zig/Away.zig`, `zig/Layer.zig`, `zig/Region.zig`, `zig/control.zig` | GPL-2.0-only |
| `zig/abi.zig` | GPL-2.0-only OR MIT |
| `src/*.rs`, `tests/memory/away.rs` | PolyForm Noncommercial 1.0.0 with the Virtax Small Company Exception |

Virtax's [LICENSE](https://github.com/boxd-sh/virtax/blob/v0.1.30/LICENSE) and [REUSE.toml](https://github.com/boxd-sh/virtax/blob/v0.1.30/REUSE.toml) are what applies.
