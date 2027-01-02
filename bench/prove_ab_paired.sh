#!/usr/bin/env bash
set -euo pipefail

# Paired order-swapped A/B noisy-neighbor benchmark driver.
# Alternates stock_first (odd pairs) and patched_first (even pairs) across PAIRS
# total pairs by delegating each pair to bench/prove_noisy_neighbor.sh.
# Writes aggregated stats to results/proof_ab_paired.json and refreshes
# results/proof_ab_kernel.json from Pair 1.

export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
AWAYCTL="${AWAYCTL:-$REPO_ROOT/target/release/awayctl}"
RESULTS_DIR="${RESULTS_DIR:-$REPO_ROOT/results}"
PAIRED_RESULTS_PATH="${PAIRED_RESULTS_PATH:-$RESULTS_DIR/proof_ab_paired.json}"
REF_RESULTS_PATH="${REF_RESULTS_PATH:-$RESULTS_DIR/proof_ab_kernel.json}"
SINGLE_HARNESS="$REPO_ROOT/bench/prove_noisy_neighbor.sh"

PAIRS="${PAIRS:-6}"
VIRTAX_TARGET="${VIRTAX_TARGET:-v0.1.30}"
MODULES_DIR="${MODULES_DIR:?set MODULES_DIR to what bench/build_modules.sh built}"
STOCK_KO="$MODULES_DIR/stock.ko"
PATCHED_KO="$MODULES_DIR/patched.ko"

if [[ ! "$PAIRS" =~ ^[0-9]+$ || "$PAIRS" -lt 2 || $((PAIRS % 2)) -ne 0 ]]; then
  echo "error: PAIRS must be a positive even integer >= 2, got '$PAIRS'" >&2
  exit 1
fi
if [[ ! -f "$SINGLE_HARNESS" ]]; then
  echo "error: single-pair harness not found at $SINGLE_HARNESS" >&2
  exit 1
fi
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

mkdir -p "$RESULTS_DIR"
TMP_DIR="$(mktemp -d /tmp/awayctl-ab-paired.XXXXXX)"
cleanup_tmp() {
  rm -rf "$TMP_DIR"
}
trap cleanup_tmp EXIT INT TERM

KERNEL_RELEASE="$(uname -r)"
STOCK_KO_SHA256="$(sha256sum "$STOCK_KO" | awk '{print $1}')"
PATCHED_KO_SHA256="$(sha256sum "$PATCHED_KO" | awk '{print $1}')"

if [[ "$STOCK_KO_SHA256" == "$PATCHED_KO_SHA256" ]]; then
  echo "error: stock and patched virtax_host.ko have identical sha256 ($STOCK_KO_SHA256)" >&2
  exit 1
fi

echo "[paired] target=$VIRTAX_TARGET kernel=$KERNEL_RELEASE pairs=$PAIRS"
echo "[paired] stock_ko=$STOCK_KO ($STOCK_KO_SHA256)"
echo "[paired] patched_ko=$PATCHED_KO ($PATCHED_KO_SHA256)"

restore_patched_module() {
  local current_source
  current_source="$(sudo "$AWAYCTL" status --json 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin).get("keep_source",""))' 2>/dev/null || true)"
  if [[ "$current_source" == "kernel" ]]; then
    echo "[paired] patched virtax_host.ko is already loaded (keep_source=kernel)"
    return 0
  fi
  echo "[paired] restoring patched virtax_host.ko ($PATCHED_KO)..."
  sudo "$AWAYCTL" audit --drain-check
  sudo systemctl stop virtax-worker.service
  local stopped_storage=0
  if lsmod | awk '$1=="virtax_host" && $3!=0 {found=1} END {exit !found}'; then
    sudo systemctl stop virtax-storage.service
    stopped_storage=1
  fi
  sudo rmmod virtax_host
  sudo insmod "$PATCHED_KO"
  if [[ "$stopped_storage" -eq 1 ]]; then
    sudo systemctl start virtax-storage.service
  fi
  sudo systemctl start virtax-worker.service
  local ready=0
  for _ in $(seq 1 30); do
    current_source="$(sudo "$AWAYCTL" status --json 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin).get("keep_source",""))' 2>/dev/null || true)"
    if [[ "$current_source" == "kernel" ]]; then
      ready=1
      break
    fi
    sleep 1
  done
  if [[ "$ready" -ne 1 ]]; then
    echo "error: failed to verify patched module loaded (keep_source='$current_source')" >&2
    return 1
  fi
  echo "[paired] patched virtax_host.ko restored (keep_source=kernel)"
}

ANY_PAIR_EXIT_FAILED=0
PAIR_FILES=()

for i in $(seq 1 "$PAIRS"); do
  if [[ $((i % 2)) -eq 1 ]]; then
    order="stock_first"
  else
    order="patched_first"
  fi
  pair_json="$TMP_DIR/pair_${i}.json"
  echo ""
  echo "############################################################"
  echo "[paired] starting pair $i/$PAIRS (order=$order)"
  echo "############################################################"

  if ! ORDER="$order" \
       VIRTAX_VERSION="$VIRTAX_TARGET" \
       AWAYCTL="$AWAYCTL" \
       MODULES_DIR="$MODULES_DIR" \
       RESULTS_PATH="$pair_json" \
       bash "$SINGLE_HARNESS"; then
    echo "[paired] WARNING: pair $i ($order) exited non-zero" >&2
    ANY_PAIR_EXIT_FAILED=1
  fi

  if [[ ! -f "$pair_json" ]]; then
    echo "error: pair $i ($order) did not produce $pair_json" >&2
    restore_patched_module || true
    exit 1
  fi

  PAIR_FILES+=("$pair_json")
  if [[ "$i" -eq 1 ]]; then
    cp "$pair_json" "$REF_RESULTS_PATH"
    echo "[paired] saved Pair 1 reference proof to $REF_RESULTS_PATH"
  fi
done

restore_patched_module
sudo "$AWAYCTL" audit --drain-check

python3 - "$PAIRED_RESULTS_PATH" "$VIRTAX_TARGET" "$KERNEL_RELEASE" \
  "$STOCK_KO_SHA256" "$PATCHED_KO_SHA256" "$ANY_PAIR_EXIT_FAILED" "${PAIR_FILES[@]}" <<'PYEOF'
import json, math, statistics, sys
from datetime import datetime, timezone

out_path = sys.argv[1]
virtax_target = sys.argv[2]
kernel_release = sys.argv[3]
stock_sha = sys.argv[4]
patched_sha = sys.argv[5]
any_exit_failed = int(sys.argv[6]) != 0
pair_paths = sys.argv[7:]

def percentile(values, p):
    s = sorted(values)
    if not s:
        return 0.0
    if len(s) == 1:
        return float(s[0])
    k = (len(s) - 1) * (p / 100.0)
    f = math.floor(k)
    c = math.ceil(k)
    if f == c:
        return float(s[int(k)])
    return float(s[f]) * (c - k) + float(s[c]) * (k - f)

def summarize(values, decimals=2):
    return {
        "median": round(float(statistics.median(values)), decimals),
        "min": round(float(min(values)), decimals),
        "max": round(float(max(values)), decimals),
        "p95": round(percentile(values, 95), decimals),
    }

pairs = []
stock_first_ratios = []
patched_first_ratios = []
metrics = {
    "stock_vma_p99_us": [],
    "patched_vma_p99_us": [],
    "p99_speedup_ratio": [],
    "stock_vma_away_bytes": [],
    "patched_vma_away_bytes": [],
    "stock_vmb_away_bytes": [],
    "patched_vmb_away_bytes": [],
    "patched_bulk_pages_per_pass": [],
    "stock_host_in_memory_bytes": [],
    "patched_host_in_memory_bytes": [],
}

keep_bytes = None
guard_interval_ms = None
guard_metrics = {}
rates = {}
all_pairs_ok = True

for idx, path in enumerate(pair_paths, start=1):
    with open(path, "r", encoding="utf-8") as f:
        raw = json.load(f)

    if keep_bytes is None:
        keep_bytes, workload = raw["keep_bytes"], raw["workload"]
        virtax_commit, patch_sha256 = raw["virtax_commit"], raw["patch_sha256"]

    order = raw["order"]
    stock = raw["stock"]
    patched = raw["patched"]

    stock_p99 = float(stock["vm_a"]["latency_under_pressure"]["p99_us"])
    patched_p99 = float(patched["vm_a"]["latency_under_pressure"]["p99_us"])
    ratio = round(stock_p99 / patched_p99, 4) if patched_p99 > 0 else 0.0

    stock_vma_away = int(stock["vm_a"]["away_bytes_peak_pressure"])
    patched_vma_away = int(patched["vm_a"]["away_bytes_peak_pressure"])
    stock_vmb_away = int(stock["vm_b"]["away_bytes_peak_pressure"])
    patched_vmb_away = int(patched["vm_b"]["away_bytes_peak_pressure"])

    delta = patched.get("away_stats_delta") or {}
    evicted = int(delta.get("pages_evicted", 0))
    bulk_passes = int(delta.get("evict_passes_bulk", 0))
    bulk_ppp = round(evicted / bulk_passes, 4) if bulk_passes > 0 else 0.0

    assertions = raw.get("assertions") or {}
    pair_passed = (
        raw.get("all_assertions_passed") is True
        and raw.get("dmesg_clean") is True
        and len(assertions) == 10
        and all(assertions.values())
        and patched_vma_away == 0
        and patched_vmb_away >= 536870912
        and bulk_ppp >= 8.0
    )
    if not pair_passed:
        all_pairs_ok = False

    pair_obj = {
        "pair_index": idx,
        "order": order,
        "generated_at": raw["generated_at"],
        "dmesg_clean": raw.get("dmesg_clean") is True,
        "all_assertions_passed": pair_passed,
        "assertions": assertions,
        "p99_improvement_ratio": ratio,
        "stock": stock,
        "patched": patched,
    }
    if "guard" in raw:
        pair_obj["guard_assertions"] = raw["guard_assertions"]
        pair_obj["guard"] = raw["guard"]
        guard_interval_ms = raw["guard_interval_ms"]
        g = raw["guard"]
        guard_p99 = float(g["vm_a"]["latency_under_pressure"]["p99_us"])
        for key, value in {
            "guard_vma_p99_us": guard_p99,
            "guard_p99_speedup_ratio": stock_p99 / guard_p99,
            "guard_vma_away_bytes": g["vm_a"]["away_bytes_peak_pressure"],
            "guard_most_away_between_passes_bytes": g["guard"]["most_away_bytes"],
            "guard_vmb_away_bytes": g["vm_b"]["away_bytes_peak_pressure"],
            "guard_host_in_memory_bytes": g["host_mid"]["in_memory"],
            "guard_mean_pass_us": g["guard"]["mean_pass_us"],
            "guard_cpu_percent_of_one": 100.0 * g["guard"]["cpu_ms"] / g["guard"]["elapsed_ms"],
        }.items():
            guard_metrics.setdefault(key, []).append(value)
    pairs.append(pair_obj)
    for arm in ("stock", "guard", "patched"):
        under_pressure = raw.get(arm, {}).get("vm_a", {}).get("latency_under_pressure", {})
        if "requests_per_second" in under_pressure:
            rates.setdefault(f"{arm}_requests_per_second", []).append(under_pressure["requests_per_second"])

    metrics["stock_vma_p99_us"].append(stock_p99)
    metrics["patched_vma_p99_us"].append(patched_p99)
    metrics["p99_speedup_ratio"].append(ratio)
    metrics["stock_vma_away_bytes"].append(stock_vma_away)
    metrics["patched_vma_away_bytes"].append(patched_vma_away)
    metrics["stock_vmb_away_bytes"].append(stock_vmb_away)
    metrics["patched_vmb_away_bytes"].append(patched_vmb_away)
    metrics["patched_bulk_pages_per_pass"].append(bulk_ppp)
    metrics["stock_host_in_memory_bytes"].append(int(stock["host_mid"]["in_memory"]))
    metrics["patched_host_in_memory_bytes"].append(int(patched["host_mid"]["in_memory"]))

    if order == "stock_first":
        stock_first_ratios.append(ratio)
    elif order == "patched_first":
        patched_first_ratios.append(ratio)

stock_first_pairs = len(stock_first_ratios)
patched_first_pairs = len(patched_first_ratios)
balanced = stock_first_pairs == patched_first_pairs and stock_first_pairs > 0

sf_med = round(float(statistics.median(stock_first_ratios)), 4) if stock_first_ratios else 0.0
pf_med = round(float(statistics.median(patched_first_ratios)), 4) if patched_first_ratios else 0.0

summary = {
    "stock_vma_p99_us": summarize(metrics["stock_vma_p99_us"], 2),
    "patched_vma_p99_us": summarize(metrics["patched_vma_p99_us"], 2),
    "p99_speedup_ratio": summarize(metrics["p99_speedup_ratio"], 4),
    "stock_vma_away_bytes": summarize(metrics["stock_vma_away_bytes"], 1),
    "patched_vma_away_bytes": summarize(metrics["patched_vma_away_bytes"], 1),
    "stock_vmb_away_bytes": summarize(metrics["stock_vmb_away_bytes"], 1),
    "patched_vmb_away_bytes": summarize(metrics["patched_vmb_away_bytes"], 1),
    "patched_bulk_pages_per_pass": summarize(metrics["patched_bulk_pages_per_pass"], 4),
    "stock_host_in_memory_bytes": summarize(metrics["stock_host_in_memory_bytes"], 1),
    "patched_host_in_memory_bytes": summarize(metrics["patched_host_in_memory_bytes"], 1),
    "stock_first_median_ratio": sf_med,
    "patched_first_median_ratio": pf_med,
}

summary.update({key: summarize(values, 2) for key, values in {**guard_metrics, **rates}.items()})

all_pairs_passed = all_pairs_ok and balanced and (not any_exit_failed)

doc = {
    "generated_at": datetime.now(timezone.utc).isoformat(),
    "workload": workload,
    "virtax_target": virtax_target,
    "kernel_release": kernel_release,
    "keep_bytes": keep_bytes,
    "virtax_commit": virtax_commit,
    "patch_sha256": patch_sha256,
    "stock_ko_sha256": stock_sha,
    "patched_ko_sha256": patched_sha,
    "pairs_total": len(pairs),
    "stock_first_pairs": stock_first_pairs,
    "patched_first_pairs": patched_first_pairs,
    "all_pairs_passed": all_pairs_passed,
    "summary": summary,
    "pairs": pairs,
}
if guard_interval_ms is not None:
    doc["guard_interval_ms"] = guard_interval_ms

with open(out_path, "w", encoding="utf-8") as f:
    json.dump(doc, f, indent=2)
    f.write("\n")

print("\n=== Paired A/B Summary ===")
print(f"virtax_target={virtax_target} kernel={kernel_release} pairs={len(pairs)} (stock_first={stock_first_pairs}, patched_first={patched_first_pairs})")
print(f"all_pairs_passed={all_pairs_passed}")
print(f"stock_first_median_ratio={sf_med:.2f}x  patched_first_median_ratio={pf_med:.2f}x")
print(json.dumps(summary, indent=2))

if not all_pairs_passed:
    sys.exit(1)
PYEOF

echo "[paired] wrote $PAIRED_RESULTS_PATH"
