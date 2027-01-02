#!/usr/bin/env bash
set -euo pipefail

# Automated A/B noisy-neighbor benchmark for awayctl v3:
#   Run A (Stock virtax_host.ko):   default blind round-robin eviction under keep=256MiB
#   Run B (Patched virtax_host.ko): VM-A pinned, VM-B bulk under keep=256MiB
# Writes structured results to results/proof_ab_kernel.json.

export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

if [[ -z "${VIRTAX_API:-}" ]]; then
  VIRTAX_API="$(ip route get 1.1.1.1 2>/dev/null | awk '{for(i=1;i<=NF;i++) if($i=="src") {print $(i+1); exit}}' || true)"
  if [[ -z "$VIRTAX_API" ]]; then
    echo "error: VIRTAX_API is unset and could not be derived from ip route" >&2
    exit 1
  fi
fi

if [[ -z "${VIRTAX_API_KEY:-}" ]]; then
  if [[ -f "$HOME/virtax-one/.virtax-state/api-key" ]]; then
    VIRTAX_API_KEY="$(cat "$HOME/virtax-one/.virtax-state/api-key")"
  else
    echo "error: VIRTAX_API_KEY is unset and ~/virtax-one/.virtax-state/api-key not found" >&2
    exit 1
  fi
fi
export VIRTAX_API VIRTAX_API_KEY

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
AWAYCTL="${AWAYCTL:-$REPO_ROOT/target/release/awayctl}"
RESULTS_DIR="${RESULTS_DIR:-$REPO_ROOT/results}"
RESULTS_PATH="${RESULTS_PATH:-$RESULTS_DIR/proof_ab_kernel.json}"
# What VM-A runs: `memory` reads random pages of its own memory, `redis` answers
# random GETs of a data set of the same size. Each probe is called and answers alike.
WORKLOAD="${WORKLOAD:-memory}"
case "$WORKLOAD" in
  memory) BASE_DISK_NAME="${BASE_DISK_NAME:-spike-base}" BASE_IMAGE="public.ecr.aws/docker/library/alpine:latest" ;;
  redis) BASE_DISK_NAME="${BASE_DISK_NAME:-redis-base}" BASE_IMAGE="public.ecr.aws/docker/library/redis:8-alpine" ;;
  *) echo "error: WORKLOAD must be 'memory' or 'redis', got '$WORKLOAD'" >&2; exit 1 ;;
esac
MODULES_DIR="${MODULES_DIR:?set MODULES_DIR to what bench/build_modules.sh built}"
STOCK_KO="$MODULES_DIR/stock.ko"
PATCHED_KO="$MODULES_DIR/patched.ko"
ORDER="${ORDER:-stock_first}"
VIRTAX_VERSION="${VIRTAX_VERSION:-v0.1.30}"
KEEP_BYTES="${KEEP_BYTES:-268435456}" # 256MiB
VMA_MB="${VMA_MB:-512}"
VMB_MB="${VMB_MB:-1536}"
PROBE_SAMPLES="${PROBE_SAMPLES:-2000}"
# When set, a third arm runs on the stock module with `awayctl guard` on VM-A,
# a pass every so many milliseconds.
GUARD_MS="${GUARD_MS:-}"

if [[ "$ORDER" != "stock_first" && "$ORDER" != "patched_first" ]]; then
  echo "error: ORDER must be 'stock_first' or 'patched_first', got '$ORDER'" >&2
  exit 1
fi

for var_name in KEEP_BYTES VMA_MB VMB_MB PROBE_SAMPLES ${GUARD_MS:+GUARD_MS}; do
  val="${!var_name}"
  if [[ ! "$val" =~ ^[0-9]+$ || "$val" -eq 0 ]]; then
    echo "error: $var_name must be a positive integer, got '$val'" >&2
    exit 1
  fi
done

mkdir -p "$RESULTS_DIR"
TMP_DIR="$(mktemp -d /tmp/awayctl-ab.XXXXXX)"
ORIG_KEEP_BYTES="4294967296"

CREATED_MACHINES=()
CREATED_DISKS=()
CLEANUP_DONE=0
LAST_MODULE_LABEL=""

json_get() {
  local key_path="$1"
  python3 -c '
import json, sys
cur = json.load(sys.stdin)
for key in sys.argv[1].split("."):
    if isinstance(cur, dict):
        cur = cur.get(key)
    elif isinstance(cur, list) and key.isdigit():
        idx = int(key)
        cur = cur[idx] if 0 <= idx < len(cur) else None
    else:
        cur = None
    if cur is None:
        break
print("" if cur is None else cur)
' "$key_path"
}

cleanup_vms() {
  set +e
  sudo "$AWAYCTL" keep "$ORIG_KEEP_BYTES" --json >/dev/null 2>&1 || true

  for mch in "${CREATED_MACHINES[@]:-}"; do
    [[ -z "$mch" ]] && continue
    echo "[cleanup] stopping and removing machine $mch..." >&2
    vx machine stop "$mch" >/dev/null 2>&1 || true
    for _ in $(seq 1 25); do
      local ph
      ph="$(vx --json machine get "$mch" 2>/dev/null | json_get "phase" 2>/dev/null || echo "")"
      [[ "$ph" == "stopped" || -z "$ph" ]] && break
      sleep 1
    done
    vx machine remove "$mch" >/dev/null 2>&1 || true
  done
  CREATED_MACHINES=()

  for dsk in "${CREATED_DISKS[@]:-}"; do
    [[ -z "$dsk" ]] && continue
    echo "[cleanup] removing disk $dsk..." >&2
    vx disk remove "$dsk" >/dev/null 2>&1 || true
  done
  CREATED_DISKS=()

  for _ in $(seq 1 20); do
    if sudo "$AWAYCTL" audit --drain-check --json >/dev/null 2>&1; then
      break
    fi
    sleep 1
  done
  set -e
}

cleanup_all() {
  if [[ "$CLEANUP_DONE" -eq 1 ]]; then
    return
  fi
  CLEANUP_DONE=1
  set +e
  cleanup_vms
  if [[ -n "$LAST_MODULE_LABEL" ]]; then
    echo "[cleanup] ensuring host is clean (leaving module '$LAST_MODULE_LABEL' loaded)..." >&2
  fi
  rm -rf "$TMP_DIR"
}
trap cleanup_all EXIT INT TERM

wait_machine_ready() {
  local mch="$1"
  for _ in $(seq 1 30); do
    local phase
    phase="$(vx --json machine get "$mch" | json_get "phase")"
    if [[ "$phase" == "running" ]]; then
      return 0
    fi
    sleep 1
  done
  echo "error: machine $mch did not reach running phase" >&2
  return 1
}

wait_exec_ready() {
  local mch="$1"
  for _ in $(seq 1 30); do
    if vx machine exec --no-terminal "$mch" -- /bin/sh -c "true" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  echo "error: machine $mch exec channel did not become ready" >&2
  return 1
}

swap_module() {
  local ko_path="$1"
  local label="$2"
  echo "[module] swapping virtax_host.ko -> $label ($ko_path)..."
  sudo "$AWAYCTL" audit --drain-check
  sudo systemctl stop virtax-worker.service
  local stopped_storage=0
  if lsmod | awk '$1=="virtax_host" && $3!=0 {found=1} END {exit !found}'; then
    sudo systemctl stop virtax-storage.service
    stopped_storage=1
  fi
  sudo rmmod virtax_host
  sudo insmod "$ko_path"
  LAST_MODULE_LABEL="$label"
  if [[ "$stopped_storage" -eq 1 ]]; then
    sudo systemctl start virtax-storage.service
  fi
  sudo systemctl start virtax-worker.service
  for _ in $(seq 1 30); do
    if sudo "$AWAYCTL" status --json >/dev/null 2>&1; then
      break
    fi
    sleep 1
  done
  sleep 1
}

find_region_for_machine() {
  local mch_id="$1"
  sudo "$AWAYCTL" top --json | python3 -c '
import json, sys
target = sys.argv[1]
data = json.load(sys.stdin)
for r in data.get("regions", []):
    if r.get("machine_id") == target:
        print(r["region"])
        break
' "$mch_id"
}

get_region_metrics() {
  local mch_id="$1"
  sudo "$AWAYCTL" top --json | python3 -c '
import json, sys
target = sys.argv[1]
data = json.load(sys.stdin)
for r in data.get("regions", []):
    if r.get("machine_id") == target:
        print(json.dumps({
            "region": r.get("region"),
            "held_bytes": r.get("held_bytes", 0),
            "away_bytes": r.get("away_bytes", 0),
            "size_bytes": r.get("size_bytes", 0),
        }))
        sys.exit(0)
print(json.dumps({"region": "", "held_bytes": 0, "away_bytes": 0, "size_bytes": 0}))
' "$mch_id"
}

build_memory_probe() {
  cat > "$TMP_DIR/latprobe.c" <<'CEOF'
#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

static int cmp_u64(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a;
    uint64_t y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static uint64_t xorshift64(uint64_t *state) {
    uint64_t x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    return x;
}

static void measure(volatile uint8_t *buf, size_t pages, int samples, const char *label) {
    uint64_t *lat_ns = calloc((size_t)samples, sizeof(uint64_t));
    if (!lat_ns) {
        perror("calloc");
        exit(2);
    }
    uint64_t rng = 0x9e3779b97f4a7c15ULL;
    volatile uint64_t sink = 0;
    for (int i = 0; i < samples; i++) {
        size_t page = (size_t)(xorshift64(&rng) % pages);
        uint64_t t0 = now_ns();
        sink += buf[page * 4096];
        uint64_t t1 = now_ns();
        lat_ns[i] = t1 - t0;
    }
    (void)sink;
    qsort(lat_ns, (size_t)samples, sizeof(uint64_t), cmp_u64);
    double p50_us = (double)lat_ns[samples / 2] / 1000.0;
    double p99_us = (double)lat_ns[(samples * 99) / 100] / 1000.0;
    double max_us = (double)lat_ns[samples - 1] / 1000.0;
    printf("%s p50_us=%.2f p99_us=%.2f max_us=%.2f samples=%d\n", label, p50_us, p99_us, max_us, samples);
    fflush(stdout);
    free(lat_ns);
}

int main(int argc, char **argv) {
    size_t mb = (argc > 1) ? (size_t)strtoull(argv[1], NULL, 10) : 512;
    int samples = (argc > 2) ? atoi(argv[2]) : 2000;
    size_t bytes = mb * 1024ULL * 1024ULL;
    size_t pages = bytes / 4096ULL;

    volatile uint8_t *buf = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (buf == MAP_FAILED) {
        perror("mmap");
        return 1;
    }
    for (size_t p = 0; p < pages; p++) {
        buf[p * 4096] = (uint8_t)(p ^ 0x5A);
    }

    measure(buf, pages, samples, "BASELINE");

    FILE *rf = fopen("/tmp/vma_ready", "w");
    if (rf) {
        fputs("ready\n", rf);
        fclose(rf);
    }

    while (access("/tmp/start_probe", F_OK) != 0) {
        usleep(100000);
    }

    measure(buf, pages, samples, "PRESSURE");
    return 0;
}
CEOF
  gcc -O2 -static -o "$TMP_DIR/latprobe" "$TMP_DIR/latprobe.c"
  chmod +x "$TMP_DIR/latprobe"
}

build_redis_probe() {
  cp "$REPO_ROOT/bench/redis_probe.sh" "$TMP_DIR/latprobe"
}

build_noisy_writer() {
  cat > "$TMP_DIR/noisy.c" <<'CEOF'
#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <unistd.h>

int main(int argc, char **argv) {
    size_t mb = (argc > 1) ? (size_t)strtoull(argv[1], NULL, 10) : 1536;
    size_t bytes = mb * 1024ULL * 1024ULL;
    size_t pages = bytes / 4096ULL;
    volatile uint8_t *buf = mmap(NULL, bytes, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (buf == MAP_FAILED) {
        perror("mmap");
        return 1;
    }
    uint8_t iter = 1;
    while (access("/tmp/stop_noisy", F_OK) != 0) {
        for (size_t p = 0; p < pages; p++) {
            buf[p * 4096] = (uint8_t)(iter + (p & 0xFF));
        }
        if (iter == 1) {
            FILE *f = fopen("/tmp/vmb_hot", "w");
            if (f) { fputs("hot\n", f); fclose(f); }
        }
        iter++;
    }
    return 0;
}
CEOF
  gcc -O2 -static -o "$TMP_DIR/noisy" "$TMP_DIR/noisy.c"
  chmod +x "$TMP_DIR/noisy"
}

run_scenario() {
  local mode="$1" # stock | guard | patched
  local out_json="$2"
  echo "=========================================="
  echo "[run:$mode] starting A/B scenario (keep=${KEEP_BYTES} B, VM-A=${VMA_MB}MiB, VM-B=${VMB_MB}MiB)"
  echo "=========================================="

  sudo "$AWAYCTL" keep "$ORIG_KEEP_BYTES" --json >/dev/null

  local d_a d_b m_a m_b
  d_a="$(vx --json disk copy "$BASE_DISK_ID" --name "ab-${mode}-vma" | json_get "id")"
  CREATED_DISKS+=("$d_a")
  d_b="$(vx --json disk copy "$BASE_DISK_ID" --name "ab-${mode}-vmb" | json_get "id")"
  CREATED_DISKS+=("$d_b")

  m_a="$(vx --json machine create "$d_a" --cpus 1 --memory 768M --name "ab-${mode}-vma" --command /bin/sh --wait -- -c "sleep 3600" | json_get "id")"
  CREATED_MACHINES+=("$m_a")
  m_b="$(vx --json machine create "$d_b" --cpus 1 --memory 2G --name "ab-${mode}-vmb" --command /bin/sh --wait -- -c "sleep 3600" | json_get "id")"
  CREATED_MACHINES+=("$m_b")

  wait_machine_ready "$m_a"
  wait_exec_ready "$m_a"
  wait_machine_ready "$m_b"
  wait_exec_ready "$m_b"

  # Copy static binaries into guests via vx machine fs write.
  vx machine fs write "$m_a" /tmp/latprobe --input "$TMP_DIR/latprobe" --mode 755
  vx machine fs write "$m_b" /tmp/noisy --input "$TMP_DIR/noisy" --mode 755

  local reg_a reg_b
  reg_a="$(find_region_for_machine "$m_a")"
  reg_b="$(find_region_for_machine "$m_b")"
  if [[ -z "$reg_a" || -z "$reg_b" ]]; then
    echo "error: failed to resolve kernel region names for VM-A ($m_a -> '$reg_a') or VM-B ($m_b -> '$reg_b')" >&2
    exit 1
  fi
  echo "[run:$mode] VM-A=$m_a (region=$reg_a), VM-B=$m_b (region=$reg_b)"

  if [[ "$mode" == "patched" ]]; then
    # VM-A is a large part of KEEP_BYTES here, or all of it, which `pin` refuses by itself.
    sudo "$AWAYCTL" pin "$reg_a" --over-limit --json > "$TMP_DIR/${mode}_pin_vma.json"
    sudo "$AWAYCTL" priority "$reg_b" bulk --json > "$TMP_DIR/${mode}_prio_vmb.json"
    echo "[run:$mode] set VM-A=pinned, VM-B=bulk"
  fi

  local stats_before
  stats_before="$(sudo "$AWAYCTL" status --json)"

  # Launch VM-A latency probe (fills VMA_MB MiB and measures RAM baseline, then waits for /tmp/start_probe).
  vx machine exec --no-terminal "$m_a" -- /bin/sh -c "nohup /tmp/latprobe ${VMA_MB} ${PROBE_SAMPLES} > /tmp/vma_probe.out 2>&1 &"
  for _ in $(seq 1 60); do
    if vx machine exec --no-terminal "$m_a" -- test -f /tmp/vma_ready >/dev/null 2>&1; then
      break
    fi
    sleep 1
  done
  if ! vx machine exec --no-terminal "$m_a" -- test -f /tmp/vma_ready >/dev/null 2>&1; then
    echo "error: VM-A did not finish warming working set" >&2
    exit 1
  fi
  echo "[run:$mode] VM-A warmed and baseline recorded"

  if [[ "$mode" == "guard" ]]; then
    sudo "$AWAYCTL" guard "$reg_a" --interval-ms "$GUARD_MS" --keep "$KEEP_BYTES" --report 1 --json \
      > "$TMP_DIR/guard.jsonl" 2> "$TMP_DIR/guard.err" &
  fi

  # Lower host keep to 256MiB and launch VM-B noisy neighbor (1.5 GiB streaming writer).
  sudo "$AWAYCTL" keep "$KEEP_BYTES" --json >/dev/null
  vx machine exec --no-terminal "$m_b" -- /bin/sh -c "nohup /tmp/noisy ${VMB_MB} > /tmp/vmb_noisy.out 2>&1 &" || true

  # Wait from the host side until VM-B drives sustained eviction pressure (put_away >= 1 GiB).
  for _ in $(seq 1 60); do
    local cur_away
    cur_away="$(sudo "$AWAYCTL" status --json | json_get "held.put_away")"
    if [[ "${cur_away:-0}" -ge 1073741824 ]]; then
      break
    fi
    sleep 1
  done
  sleep 4

  # Snapshot VM-A and VM-B away/held bytes while eviction pressure is active.
  local vma_metrics_pre vmb_metrics_pre status_mid
  vma_metrics_pre="$(get_region_metrics "$m_a")"
  vmb_metrics_pre="$(get_region_metrics "$m_b")"
  status_mid="$(sudo "$AWAYCTL" status --json)"

  # Trigger VM-A random-read latency probe under sustained pressure!
  vx machine exec --no-terminal "$m_a" -- /bin/sh -c "touch /tmp/start_probe"
  for _ in $(seq 1 90); do
    if vx machine exec --no-terminal "$m_a" -- grep -q "^PRESSURE " /tmp/vma_probe.out >/dev/null 2>&1; then
      break
    fi
    sleep 1
  done
  local probe_out
  probe_out="$(vx machine exec --no-terminal "$m_a" -- cat /tmp/vma_probe.out)"
  echo "[run:$mode] probe output:"
  echo "$probe_out"

  local vma_metrics_post vmb_metrics_post status_after
  vma_metrics_post="$(get_region_metrics "$m_a")"
  vmb_metrics_post="$(get_region_metrics "$m_b")"
  status_after="$(sudo "$AWAYCTL" status --json)"

  if [[ "$mode" == "guard" ]]; then
    # Matches awayctl itself, not the sudo that started it.
    sudo pkill -TERM -f "^$AWAYCTL guard $reg_a " || true
    wait "$!" || { echo "error: awayctl guard failed: $(cat "$TMP_DIR/guard.err")" >&2; exit 1; }
  fi

  # Stop VM-B writer cleanly.
  vx machine exec --no-terminal "$m_b" -- /bin/sh -c "touch /tmp/stop_noisy" >/dev/null 2>&1 || true

  # Save per-run JSON.
  python3 - "$out_json" "$mode" "$m_a" "$m_b" "$reg_a" "$reg_b" \
    "$vma_metrics_pre" "$vmb_metrics_pre" "$vma_metrics_post" "$vmb_metrics_post" \
    "$status_mid" "$status_after" "$stats_before" "$probe_out" "$TMP_DIR/guard.jsonl" <<'PYEOF'
import json, re, sys

out_path, mode, m_a, m_b, reg_a, reg_b = sys.argv[1:7]
vma_pre = json.loads(sys.argv[7])
vmb_pre = json.loads(sys.argv[8])
vma_post = json.loads(sys.argv[9])
vmb_post = json.loads(sys.argv[10])
status_mid = json.loads(sys.argv[11])
status_after = json.loads(sys.argv[12])
status_before = json.loads(sys.argv[13])
probe_text = sys.argv[14]
guard = None
if mode == "guard":
    with open(sys.argv[15], "r", encoding="utf-8") as f:
        guard = json.loads(f.read().splitlines()[-1])

def parse_probe(label):
    m = re.search(rf"^{label}\s+p50_us=([0-9.]+)\s+p99_us=([0-9.]+)\s+max_us=([0-9.]+)\s+samples=(\d+)", probe_text, re.M)
    if not m:
        return None
    rate = re.search(rf"^{label}\s.* requests_per_second=([0-9.]+)", probe_text, re.M)
    return {
        **({"requests_per_second": float(rate.group(1))} if rate else {}),
        "p50_us": float(m.group(1)),
        "p99_us": float(m.group(2)),
        "max_us": float(m.group(3)),
        "samples": int(m.group(4)),
    }

before_stats = status_before.get("away_stats")
after_stats = status_after.get("away_stats")
delta_stats = None
if before_stats and after_stats:
    delta_stats = {
        k: after_stats[k] - before_stats[k]
        for k in [
            "pages_evicted",
            "pages_brought_in",
            "bring_faults",
            "evict_skips_pinned",
            "evict_passes_bulk",
            "evict_passes_normal",
            "evict_passes_high",
        ]
    }

obj = {
    "mode": mode,
    "abi_version": status_after.get("abi_version"),
    "keep_source": status_after.get("keep_source"),
    "vm_a": {
        "machine_id": m_a,
        "region": reg_a,
        "away_bytes_peak_pressure": max(vma_pre["away_bytes"], vma_post["away_bytes"]),
        "pre_probe": vma_pre,
        "post_probe": vma_post,
        "latency_baseline": parse_probe("BASELINE"),
        "latency_under_pressure": parse_probe("PRESSURE"),
    },
    "vm_b": {
        "machine_id": m_b,
        "region": reg_b,
        "away_bytes_peak_pressure": max(vmb_pre["away_bytes"], vmb_post["away_bytes"]),
        "pre_probe": vmb_pre,
        "post_probe": vmb_post,
    },
    "host_mid": status_mid.get("held"),
    "host_after": status_after.get("held"),
    "away_stats": after_stats,
    "away_stats_delta": delta_stats,
}
if guard:
    obj["guard"] = guard

with open(out_path, "w", encoding="utf-8") as f:
    json.dump(obj, f, indent=2)
    f.write("\n")
PYEOF

  cleanup_vms
}

if [[ ! -x "$AWAYCTL" ]]; then
  echo "error: awayctl binary not found at $AWAYCTL" >&2
  exit 1
fi
if [[ ! -f "$STOCK_KO" ]]; then
  echo "error: stock virtax_host.ko not found at $STOCK_KO" >&2
  exit 1
fi
if [[ ! -f "$PATCHED_KO" ]]; then
  echo "error: patched virtax_host.ko not found at $PATCHED_KO" >&2
  exit 1
fi

# Both modules have to be the builds their manifest names, from one release: a
# baseline from another would compare two releases, not the patch.
python3 - "$MODULES_DIR" "$VIRTAX_VERSION" "$REPO_ROOT/patches/0001-tiered-eviction-and-away-stats.patch" <<'PYEOF'
import hashlib, json, pathlib, sys
modules, version, patch = pathlib.Path(sys.argv[1]), sys.argv[2], pathlib.Path(sys.argv[3])
built = json.loads((modules / "modules.json").read_text())
sha = lambda path: hashlib.sha256(path.read_bytes()).hexdigest()
found = {"virtax_version": version, "patch_sha256": sha(patch),
         "stock_ko_sha256": sha(modules / "stock.ko"), "patched_ko_sha256": sha(modules / "patched.ko")}
for key, value in found.items():
    if built[key] != value:
        sys.exit(f"error: {key} is {value}, but modules.json says {built[key]}: run bench/build_modules.sh again")
PYEOF

echo "[setup] checking base disk '$BASE_DISK_NAME'..."
BASE_DISK_ID="$(vx --json disk list | python3 -c "
import json, sys
name = sys.argv[1]
for d in json.load(sys.stdin).get('disks', []):
    if d.get('name') == name and d.get('ready'):
        print(d['id'])
        break
" "$BASE_DISK_NAME")"

if [[ -z "$BASE_DISK_ID" ]]; then
  BASE_DISK_ID="$(vx --json disk from-image "$BASE_IMAGE" --name "$BASE_DISK_NAME" | json_get "id")"
  vx disk wait "$BASE_DISK_ID"
fi

ORIG_KEEP_FROM_HOST="$(sudo "$AWAYCTL" status --json | python3 -c '
import json, sys
d = json.load(sys.stdin)
val = (d.get("away_stats") or {}).get("keep_bytes")
if val is None:
    val = (d.get("worker_put_away") or {}).get("keep_bytes")
print("" if val is None else val)
' || true)"
if [[ "$ORIG_KEEP_FROM_HOST" =~ ^[0-9]+$ && "$ORIG_KEEP_FROM_HOST" -ge 8192 ]]; then
  ORIG_KEEP_BYTES="$ORIG_KEEP_FROM_HOST"
fi
echo "[setup] original host keep ceiling: ${ORIG_KEEP_BYTES} B"

echo "[setup] building guest probes ($WORKLOAD + noisy)..."
"build_${WORKLOAD}_probe"
build_noisy_writer

DMESG_MARK="awayctl-ab: start $(date +%s%N)"
echo "$DMESG_MARK" | sudo tee /dev/kmsg >/dev/null
KERNEL_RELEASE="$(uname -r)"
STOCK_KO_SHA256="$(sha256sum "$STOCK_KO" | awk '{print $1}')"
PATCHED_KO_SHA256="$(sha256sum "$PATCHED_KO" | awk '{print $1}')"

if [[ "$ORDER" == "stock_first" ]]; then
  swap_module "$STOCK_KO" "stock"
  run_scenario "stock" "$TMP_DIR/run_stock.json"
  [[ -z "$GUARD_MS" ]] || run_scenario "guard" "$TMP_DIR/run_guard.json"
  swap_module "$PATCHED_KO" "patched"
  run_scenario "patched" "$TMP_DIR/run_patched.json"
else
  swap_module "$PATCHED_KO" "patched"
  run_scenario "patched" "$TMP_DIR/run_patched.json"
  swap_module "$STOCK_KO" "stock"
  [[ -z "$GUARD_MS" ]] || run_scenario "guard" "$TMP_DIR/run_guard.json"
  run_scenario "stock" "$TMP_DIR/run_stock.json"
fi

# Check dmesg across the entire A/B benchmark.
sudo dmesg | sed -n "/$DMESG_MARK/,\$p" > "$TMP_DIR/dmesg_ab.txt"
DMESG_CLEAN=true
if [[ ! -s "$TMP_DIR/dmesg_ab.txt" ]]; then
  echo "error: the kernel log wrapped past the start of the run, so it cannot be called clean" >&2
  DMESG_CLEAN=false
elif grep -iE 'oops|bug:|warning:|rip:|call trace|soft lockup|hard lockup|deadlock|stack-protector' "$TMP_DIR/dmesg_ab.txt" >&2; then
  DMESG_CLEAN=false
fi

python3 - "$TMP_DIR/run_stock.json" "$TMP_DIR/run_patched.json" "$RESULTS_PATH" "$DMESG_CLEAN" "$KEEP_BYTES" "$ORDER" "$VIRTAX_VERSION" "$KERNEL_RELEASE" "$STOCK_KO_SHA256" "$PATCHED_KO_SHA256" "$MODULES_DIR/modules.json" "$WORKLOAD" ${GUARD_MS:+"$TMP_DIR/run_guard.json" "$GUARD_MS"} <<'PYEOF'
import json, sys
from datetime import datetime, timezone

with open(sys.argv[1], "r", encoding="utf-8") as f:
    stock = json.load(f)
with open(sys.argv[2], "r", encoding="utf-8") as f:
    patched = json.load(f)
out_path = sys.argv[3]
dmesg_clean = sys.argv[4] == "true"
keep_bytes = int(sys.argv[5])
order = sys.argv[6]
virtax_version = sys.argv[7]
kernel_release = sys.argv[8]
stock_ko_sha256 = sys.argv[9]
patched_ko_sha256 = sys.argv[10]
with open(sys.argv[11], "r", encoding="utf-8") as f:
    modules = json.load(f)
workload = sys.argv[12]

stock_vma_away = stock["vm_a"]["away_bytes_peak_pressure"]
patched_vma_away = patched["vm_a"]["away_bytes_peak_pressure"]
patched_vmb_away = patched["vm_b"]["away_bytes_peak_pressure"]
patched_delta = patched.get("away_stats_delta") or {}
patched_skips = patched_delta.get("evict_skips_pinned", 0)
patched_evicted = patched_delta.get("pages_evicted", 0)
patched_bulk_passes = patched_delta.get("evict_passes_bulk", 0)
patched_pages_per_bulk_pass = (patched_evicted / patched_bulk_passes) if patched_bulk_passes > 0 else 0.0
patched_features = (patched.get("away_stats") or {}).get("features", 0)

stock_p99 = (stock["vm_a"].get("latency_under_pressure") or {}).get("p99_us", 0.0)
stock_base_p99 = (stock["vm_a"].get("latency_baseline") or {}).get("p99_us", 0.0)
patched_p99 = (patched["vm_a"].get("latency_under_pressure") or {}).get("p99_us", 0.0)
patched_base_p99 = (patched["vm_a"].get("latency_baseline") or {}).get("p99_us", 0.0)
p99_improvement_ratio = (stock_p99 / patched_p99) if patched_p99 > 0 else 0.0

assertions = {
    "stock_vma_evicted": stock_vma_away > 0,
    "patched_vma_zero_away": patched_vma_away == 0,
    "patched_vmb_absorbed_eviction": patched_vmb_away > 0,
    "patched_vmb_symmetric_pressure": patched_vmb_away >= 536870912,
    "patched_bulk_eviction_batched": patched_pages_per_bulk_pass >= 8.0,
    "patched_skips_pinned_gt_zero": patched_skips > 0,
    "patched_features_eq_3": patched_features == 3,
    "patched_keep_source_kernel": patched.get("keep_source") == "kernel",
    "stock_keep_source_config": stock.get("keep_source") == "config",
    "dmesg_clean": dmesg_clean,
}

result = {
    "generated_at": datetime.now(timezone.utc).isoformat(),
    "workload": workload,
    "virtax_version": virtax_version,
    "kernel_release": kernel_release,
    "order": order,
    "keep_bytes": keep_bytes,
    "virtax_commit": modules["virtax_commit"],
    "patch_sha256": modules["patch_sha256"],
    "stock_ko_sha256": stock_ko_sha256,
    "patched_ko_sha256": patched_ko_sha256,
    "dmesg_clean": dmesg_clean,
    "all_assertions_passed": all(assertions.values()),
    "assertions": assertions,
    "summary": {
        "stock_vma_away_bytes": stock_vma_away,
        "patched_vma_away_bytes": patched_vma_away,
        "patched_vmb_away_bytes": patched_vmb_away,
        "stock_host_in_memory_bytes": stock["host_mid"]["in_memory"],
        "patched_host_in_memory_bytes": patched["host_mid"]["in_memory"],
        "stock_vma_baseline_p99_us": stock_base_p99,
        "stock_vma_pressure_p99_us": stock_p99,
        "patched_vma_baseline_p99_us": patched_base_p99,
        "patched_vma_pressure_p99_us": patched_p99,
        "p99_improvement_ratio": round(p99_improvement_ratio, 4),
        "patched_evict_skips_pinned_delta": patched_skips,
        "patched_pages_evicted_delta": patched_evicted,
        "patched_evict_passes_bulk_delta": patched_bulk_passes,
        "patched_pages_per_bulk_pass": round(patched_pages_per_bulk_pass, 2),
    },
    "stock": stock,
    "patched": patched,
}

if len(sys.argv) > 13:
    with open(sys.argv[13], "r", encoding="utf-8") as f:
        guard = json.load(f)
    guard_assertions = {
        "guard_ran_on_the_stock_module": guard.get("keep_source") == "config",
        "guard_vma_zero_away": guard["vm_a"]["away_bytes_peak_pressure"] == 0,
        "guard_vmb_symmetric_pressure": guard["vm_b"]["away_bytes_peak_pressure"] >= 536870912,
    }
    result["guard_interval_ms"] = int(sys.argv[14])
    result["guard_assertions"] = guard_assertions
    result["all_assertions_passed"] = result["all_assertions_passed"] and all(guard_assertions.values())
    result["guard"] = guard
    print(json.dumps({"guard_assertions": guard_assertions, "guard": guard["guard"],
                      "guard_vma_pressure": guard["vm_a"]["latency_under_pressure"]}, indent=2))

with open(out_path, "w", encoding="utf-8") as f:
    json.dump(result, f, indent=2)
    f.write("\n")

print(json.dumps({
    "all_assertions_passed": result["all_assertions_passed"],
    "assertions": assertions,
    "summary": result["summary"],
}, indent=2))

if not result["all_assertions_passed"]:
    sys.exit(1)
PYEOF

echo "[done] A/B proof written to $RESULTS_PATH"
