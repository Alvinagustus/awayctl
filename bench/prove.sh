#!/usr/bin/env bash
set -euo pipefail

# Deterministic 3-proof live benchmark harness for awayctl on a Virtax worker host.
# Runs Proofs 1, 2, and 3 end-to-end and writes results/proof.json.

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
RESULTS_PATH="${RESULTS_PATH:-$RESULTS_DIR/proof.json}"
BASE_DISK_NAME="${BASE_DISK_NAME:-spike-base}"
ALPINE_IMAGE="public.ecr.aws/docker/library/alpine:latest"

mkdir -p "$RESULTS_DIR"
TMP_DIR="$(mktemp -d /tmp/awayctl-prove.XXXXXX)"

CREATED_MACHINES=()
CREATED_POINTS=()
CREATED_DISKS=()
WATCH_PID=""
ORIG_KEEP_BYTES="4294967296"
CLEANUP_DONE=0
PROOF_WRITTEN=0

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

read_heartbeat() {
  local mch="$1"
  vx machine exec --no-terminal "$mch" -- /bin/sh -c "cat /tmp/hb 2>/dev/null || echo 0" | tr -d '[:space:]'
}

cleanup() {
  if [[ "$CLEANUP_DONE" -eq 1 ]]; then
    return
  fi
  CLEANUP_DONE=1
  set +e

  if [[ -n "$WATCH_PID" ]]; then
    echo "[cleanup] stopping watch process $WATCH_PID..." >&2
    sudo kill -INT "$WATCH_PID" 2>/dev/null || true
    wait "$WATCH_PID" 2>/dev/null || true
    WATCH_PID=""
  fi

  echo "[cleanup] restoring put_away keep to ${ORIG_KEEP_BYTES} B..." >&2
  local restore_exit=0
  sudo "$AWAYCTL" keep "$ORIG_KEEP_BYTES" --json >/dev/null 2>&1 || restore_exit=$?

  for mch in "${CREATED_MACHINES[@]:-}"; do
    [[ -z "$mch" ]] && continue
    echo "[cleanup] stopping and removing machine $mch..." >&2
    vx machine stop "$mch" >/dev/null 2>&1 || true
    for _ in $(seq 1 20); do
      local ph
      ph="$(vx --json machine get "$mch" 2>/dev/null | json_get "phase" 2>/dev/null || echo "")"
      [[ "$ph" == "stopped" || -z "$ph" ]] && break
      sleep 1
    done
    vx machine remove "$mch" >/dev/null 2>&1 || true
  done

  for pt in "${CREATED_POINTS[@]:-}"; do
    [[ -z "$pt" ]] && continue
    echo "[cleanup] removing point $pt..." >&2
    vx point remove "$pt" >/dev/null 2>&1 || true
  done

  for dsk in "${CREATED_DISKS[@]:-}"; do
    [[ -z "$dsk" ]] && continue
    echo "[cleanup] removing disk $dsk..." >&2
    vx disk remove "$dsk" >/dev/null 2>&1 || true
  done

  local final_audit_exit=1
  local final_audit_json='{}'
  for _ in $(seq 1 15); do
    final_audit_json="$(sudo "$AWAYCTL" audit --drain-check --json 2>/dev/null)"
    final_audit_exit=$?
    if [[ "$final_audit_exit" -eq 0 ]]; then
      break
    fi
    sleep 1
  done

  echo "[cleanup] final audit --drain-check exit=$final_audit_exit" >&2

  if [[ "$PROOF_WRITTEN" -eq 1 && -f "$RESULTS_PATH" ]]; then
    python3 - "$RESULTS_PATH" "$final_audit_exit" "$final_audit_json" "$ORIG_KEEP_BYTES" "$restore_exit" <<'PYEOF'
import json, sys
path = sys.argv[1]
exit_code = int(sys.argv[2])
audit_obj = json.loads(sys.argv[3]) if sys.argv[3].strip() else {}
orig_keep = int(sys.argv[4])
restore_exit = int(sys.argv[5])
with open(path, "r", encoding="utf-8") as f:
    data = json.load(f)
data["cleanup"] = {
    "restored_keep_bytes": orig_keep if restore_exit == 0 else None,
    "restore_exit_code": restore_exit,
    "audit_exit_code": exit_code,
    "drain_ready": audit_obj.get("drain_ready", False),
    "blocker_count": audit_obj.get("blocker_count", -1),
    "remaining_regions": audit_obj.get("listed_regions", -1),
    "remaining_put_away_bytes": audit_obj.get("kernel_held", {}).get("put_away", -1),
}
with open(path, "w", encoding="utf-8") as f:
    json.dump(data, f, indent=2)
    f.write("\n")
PYEOF
  fi

  sudo rm -f "$TMP_DIR/psi-probe.bin" 2>/dev/null || true
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT INT TERM

if [[ ! -x "$AWAYCTL" ]]; then
  echo "error: awayctl binary not found or not executable at $AWAYCTL" >&2
  exit 1
fi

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
  echo "[setup] '$BASE_DISK_NAME' missing; pulling $ALPINE_IMAGE..."
  BASE_DISK_ID="$(vx --json disk from-image "$ALPINE_IMAGE" --name "$BASE_DISK_NAME" | json_get "id")"
  vx disk wait "$BASE_DISK_ID"
fi
echo "[setup] using base disk $BASE_DISK_ID ($BASE_DISK_NAME)"

ORIG_KEEP_FROM_WORKER="$(sudo "$AWAYCTL" status --json | json_get "worker_put_away.keep_bytes" || true)"
if [[ "$ORIG_KEEP_FROM_WORKER" =~ ^[0-9]+$ && "$ORIG_KEEP_FROM_WORKER" -ge 4096 ]]; then
  ORIG_KEEP_BYTES="$ORIG_KEEP_FROM_WORKER"
fi
echo "[setup] original worker keep ceiling: ${ORIG_KEEP_BYTES} B"

sudo "$AWAYCTL" keep "$ORIG_KEEP_BYTES" --json >/dev/null

copy_disk() {
  local name="$1"
  vx --json disk copy "$BASE_DISK_ID" --name "$name" | json_get "id"
}

echo "[proof1] copying 4 disks and booting 4 microVMs (2 hot, 2 cold)..."
D_HOT1="$(copy_disk prove-hot-1)"
CREATED_DISKS+=("$D_HOT1")
D_HOT2="$(copy_disk prove-hot-2)"
CREATED_DISKS+=("$D_HOT2")
D_COLD1="$(copy_disk prove-cold-1)"
CREATED_DISKS+=("$D_COLD1")
D_COLD2="$(copy_disk prove-cold-2)"
CREATED_DISKS+=("$D_COLD2")

HOT_CMD='mkdir -p /mnt/ram; mount -t tmpfs -o size=800M tmpfs /mnt/ram 2>/dev/null || true; dd if=/dev/urandom of=/mnt/ram/fill bs=1M count=450 2>/dev/null; i=0; while true; do i=$((i+1)); echo "$i" > /tmp/hb; sleep 1; done'
COLD_CMD='mkdir -p /mnt/ram; mount -t tmpfs -o size=800M tmpfs /mnt/ram 2>/dev/null || true; dd if=/dev/urandom of=/mnt/ram/fill bs=1M count=600 2>/dev/null; sleep 3600'

M_HOT1="$(vx --json machine create "$D_HOT1" --cpus 1 --memory 1G --name prove-hot-1 --command /bin/sh --wait -- -c "$HOT_CMD" | json_get "id")"
CREATED_MACHINES+=("$M_HOT1")
M_HOT2="$(vx --json machine create "$D_HOT2" --cpus 1 --memory 1G --name prove-hot-2 --command /bin/sh --wait -- -c "$HOT_CMD" | json_get "id")"
CREATED_MACHINES+=("$M_HOT2")
M_COLD1="$(vx --json machine create "$D_COLD1" --cpus 1 --memory 1G --name prove-cold-1 --command /bin/sh --wait -- -c "$COLD_CMD" | json_get "id")"
CREATED_MACHINES+=("$M_COLD1")
M_COLD2="$(vx --json machine create "$D_COLD2" --cpus 1 --memory 1G --name prove-cold-2 --command /bin/sh --wait -- -c "$COLD_CMD" | json_get "id")"
CREATED_MACHINES+=("$M_COLD2")

for m in "$M_HOT1" "$M_HOT2" "$M_COLD1" "$M_COLD2"; do
  wait_machine_ready "$m"
  wait_exec_ready "$m"
done

echo "[proof1] waiting for guest tmpfs allocations to fault into RAM..."
for _ in $(seq 1 30); do
  IN_MEM="$(sudo "$AWAYCTL" status --json | json_get "held.in_memory")"
  if [[ "${IN_MEM:-0}" -ge 1600000000 ]]; then
    break
  fi
  sleep 1
done

for _ in $(seq 1 15); do
  H1_CHECK="$(read_heartbeat "$M_HOT1")"
  H2_CHECK="$(read_heartbeat "$M_HOT2")"
  if [[ "${H1_CHECK:-0}" -ge 1 && "${H2_CHECK:-0}" -ge 1 ]]; then
    break
  fi
  sleep 1
done
sleep 2

VMM_PIDS_BEFORE="$(pgrep -x virtax-vmm | sort | tr '\n' ' ' | xargs)"
HB1_BEFORE="$(read_heartbeat "$M_HOT1")"
HB2_BEFORE="$(read_heartbeat "$M_HOT2")"
STATUS_BEFORE="$(sudo "$AWAYCTL" status --json)"

echo "[proof1] calling awayctl keep 256MiB..."
set +e
KEEP_256="$(sudo "$AWAYCTL" keep 256MiB --json)"
KEEP_256_EXIT=$?
set -e
sleep 4
STATUS_AFTER_256="$(sudo "$AWAYCTL" status --json)"

echo "[proof1] calling awayctl keep 128MiB while put_away > 0..."
set +e
KEEP_128="$(sudo "$AWAYCTL" keep 128MiB --json)"
KEEP_128_EXIT=$?
set -e
sleep 3
STATUS_AFTER_128="$(sudo "$AWAYCTL" status --json)"

echo "[proof1] calling awayctl keep 4GiB (relax)..."
set +e
KEEP_4G="$(sudo "$AWAYCTL" keep 4GiB --json)"
KEEP_4G_EXIT=$?
set -e
sleep 2
STATUS_AFTER_4G="$(sudo "$AWAYCTL" status --json)"

VMM_PIDS_AFTER="$(pgrep -x virtax-vmm | sort | tr '\n' ' ' | xargs)"
HB1_AFTER="$(read_heartbeat "$M_HOT1")"
HB2_AFTER="$(read_heartbeat "$M_HOT2")"

printf '%s\n' "$STATUS_BEFORE" > "$TMP_DIR/p1_status_before.json"
printf '%s\n' "$KEEP_256" > "$TMP_DIR/p1_keep_256.json"
printf '%s\n' "$STATUS_AFTER_256" > "$TMP_DIR/p1_status_256.json"
printf '%s\n' "$KEEP_128" > "$TMP_DIR/p1_keep_128.json"
printf '%s\n' "$STATUS_AFTER_128" > "$TMP_DIR/p1_status_128.json"
printf '%s\n' "$KEEP_4G" > "$TMP_DIR/p1_keep_4g.json"
printf '%s\n' "$STATUS_AFTER_4G" > "$TMP_DIR/p1_status_4g.json"

echo "[proof2] capturing point from prove-cold-1 and booting forked sibling VM..."
PT_ID="$(vx --json machine capture "$M_COLD1" --name prove-pt-cold1 | json_get "id")"
CREATED_POINTS+=("$PT_ID")
vx point wait "$PT_ID"

PT_DISK_ID="$(vx --json point get "$PT_ID" | python3 -c "
import json, sys
d = json.load(sys.stdin)
disks = d.get('disks', [])
if isinstance(disks, list) and disks:
    first = disks[0]
    print(first.get('id') or first.get('disk') or '')
elif isinstance(disks, dict):
    for v in disks.values():
        if isinstance(v, str):
            print(v); break
        if isinstance(v, dict) and v.get('id'):
            print(v['id']); break
")"
if [[ -z "$PT_DISK_ID" ]]; then
  echo "error: could not determine point boot disk id for $PT_ID" >&2
  vx --json point get "$PT_ID" >&2
  exit 1
fi

D_SIB1="$(vx --json disk copy "$PT_DISK_ID" --name prove-sib-1 | json_get "id")"
CREATED_DISKS+=("$D_SIB1")
M_SIB1="$(vx --json machine create "$D_SIB1" --point "$PT_ID" --name prove-sib-1 --wait | json_get "id")"
CREATED_MACHINES+=("$M_SIB1")
wait_machine_ready "$M_SIB1"
wait_exec_ready "$M_SIB1"

vx machine exec --no-terminal "$M_SIB1" -- /bin/sh -c "dd if=/dev/urandom of=/mnt/ram/sibling_unique bs=1M count=64 2>/dev/null || dd if=/dev/urandom of=/tmp/sibling_unique bs=1M count=64 2>/dev/null" || true
sleep 2

sudo "$AWAYCTL" keep 256MiB --json >/dev/null
sleep 4

echo "[proof2] collecting awayctl top --json, layers --json, and audit --drain-check --json..."
sudo "$AWAYCTL" top --json > "$TMP_DIR/p2_top.json"
sudo "$AWAYCTL" layers --json > "$TMP_DIR/p2_layers.json"

set +e
sudo "$AWAYCTL" audit --drain-check --json > "$TMP_DIR/p2_audit.json"
AUDIT_EXIT=$?
set -e

echo "[proof2] audit --drain-check exit=$AUDIT_EXIT"

echo "[proof3] warming hot VMs back into host RAM before closed-loop watch..."
sudo "$AWAYCTL" keep 768MiB --json >/dev/null
vx machine exec --no-terminal "$M_HOT1" -- /bin/sh -c "cat /mnt/ram/fill >/dev/null 2>&1 || true" >/dev/null 2>&1 || true
vx machine exec --no-terminal "$M_HOT2" -- /bin/sh -c "cat /mnt/ram/fill >/dev/null 2>&1 || true" >/dev/null 2>&1 || true
sleep 2

echo "[proof3] running closed-loop awayctl watch (24s) with live relax -> PSI pressure tighten -> eviction -> cooldown..."
set +e
sudo timeout -s INT 24 "$AWAYCTL" watch \
  --initial-keep 768MiB \
  --min-keep 128MiB \
  --max-keep 4GiB \
  --step 128MiB \
  --psi-metric some \
  --psi-high 1.0 \
  --psi-low 0.2 \
  --min-room 256MiB \
  --cooldown 2 \
  --interval 1 \
  --restore-on-exit \
  --json > "$TMP_DIR/p3_watch.jsonl" 2> "$TMP_DIR/p3_watch.stderr" &
WATCH_PID=$!
# Let watch perform at least one idle relax + cooldown first, then trigger bounded cgroup memory reclaim.
sleep 3
sudo systemd-run --scope -p MemoryHigh=4M -p MemoryMax=16M -- python3 -c '
import os, sys, time
p = sys.argv[1]
end = time.time() + 8.0
buf = bytearray(6 * 1024 * 1024)
try:
    with open(p, "wb") as f:
        f.write(b"\x5a" * (24 * 1024 * 1024))
    while time.time() < end:
        with open(p, "rb") as f:
            while f.read(1024 * 1024):
                pass
        for i in range(0, len(buf), 4096):
            buf[i] = (buf[i] + 1) & 0xff
finally:
    if os.path.exists(p):
        os.unlink(p)
' "$TMP_DIR/psi-probe.bin" >/dev/null 2>&1 || true
wait "$WATCH_PID"
WATCH_EXIT=$?
WATCH_PID=""
set -e

echo "[results] assembling $RESULTS_PATH..."
set +e
python3 - "$TMP_DIR" "$RESULTS_PATH" \
  "$VMM_PIDS_BEFORE" "$VMM_PIDS_AFTER" \
  "$HB1_BEFORE" "$HB1_AFTER" "$HB2_BEFORE" "$HB2_AFTER" \
  "$KEEP_256_EXIT" "$KEEP_128_EXIT" "$KEEP_4G_EXIT" \
  "$AUDIT_EXIT" "$WATCH_EXIT" \
  "$M_HOT1" "$M_HOT2" "$M_COLD1" "$M_COLD2" "$M_SIB1" "$PT_ID" <<'PYEOF'
import json, os, sys
from collections import Counter
from datetime import datetime, timezone

tmp = sys.argv[1]
out_path = sys.argv[2]
pids_before = sys.argv[3].split()
pids_after = sys.argv[4].split()
hb1_before, hb1_after = int(sys.argv[5] or 0), int(sys.argv[6] or 0)
hb2_before, hb2_after = int(sys.argv[7] or 0), int(sys.argv[8] or 0)
k256_exit, k128_exit, k4g_exit = int(sys.argv[9]), int(sys.argv[10]), int(sys.argv[11])
audit_exit = int(sys.argv[12])
watch_exit = int(sys.argv[13])
machines = {
    "hot_1": sys.argv[14],
    "hot_2": sys.argv[15],
    "cold_1": sys.argv[16],
    "cold_2": sys.argv[17],
    "sibling_1": sys.argv[18],
}
point_id = sys.argv[19]

def load_json(name):
    with open(os.path.join(tmp, name), "r", encoding="utf-8") as f:
        return json.load(f)

p1_sb = load_json("p1_status_before.json")
p1_k256 = load_json("p1_keep_256.json")
p1_s256 = load_json("p1_status_256.json")
p1_k128 = load_json("p1_keep_128.json")
p1_s128 = load_json("p1_status_128.json")
p1_k4g = load_json("p1_keep_4g.json")
p1_s4g = load_json("p1_status_4g.json")

p2_top = load_json("p2_top.json")
p2_layers = load_json("p2_layers.json")
p2_audit = load_json("p2_audit.json")

watch_events = []
watch_path = os.path.join(tmp, "p3_watch.jsonl")
with open(watch_path, "r", encoding="utf-8") as f:
    for line in f:
        line = line.strip()
        if line.startswith("{"):
            watch_events.append(json.loads(line))

action_counts = dict(Counter(e.get("action", "unknown") for e in watch_events))
uncontended_latency = p1_k256["latency_us"]
active_eviction_latencies = [p1_k128["latency_us"], p1_k4g["latency_us"]]
all_latencies = [uncontended_latency] + active_eviction_latencies
sorted_latencies = sorted(all_latencies)
median_latency = sorted_latencies[len(sorted_latencies) // 2]
zero_ebusy = (k256_exit == 0 and k128_exit == 0 and k4g_exit == 0)

put_away_before = p1_sb["held"]["put_away"]
put_away_256 = p1_s256["held"]["put_away"]
put_away_128 = p1_s128["held"]["put_away"]
put_away_4g = p1_s4g["held"]["put_away"]

shared_layers = [l for l in p2_layers.get("layers", []) if l.get("is_shared")]
total_shared_cow_bytes = sum(l.get("total_bytes", 0) for l in shared_layers)
total_unique_bytes = sum(r.get("unique_bytes", 0) for r in p2_top.get("regions", []))
rec = p2_top.get("reconciliation", {})

proof1_pass = (
    pids_before == pids_after
    and len(pids_before) >= 4
    and hb1_after > hb1_before
    and hb2_after > hb2_before
    and put_away_256 > 0
    and put_away_128 > 0
    and zero_ebusy
    and uncontended_latency < 1000
    and all(us < 10_000 for us in all_latencies)
)

proof2_pass = (
    len(shared_layers) > 0
    and total_shared_cow_bytes > 0
    and total_unique_bytes > 0
    and audit_exit == 2
    and p2_audit.get("drain_ready") is False
)

relax_count = action_counts.get("relax", 0)
tighten_count = action_counts.get("tighten", 0)
transition_count = relax_count + tighten_count
cooldown_count = action_counts.get("cooldown", 0)
first_tighten_idx = next((i for i, e in enumerate(watch_events) if e.get("action") == "tighten"), None)
if first_tighten_idx is not None:
    pre_tighten_in_mem = max(e.get("in_memory_bytes", 0) for e in watch_events[: first_tighten_idx + 1])
    post_tighten_in_mem = min(e.get("in_memory_bytes", 0) for e in watch_events[first_tighten_idx:])
    pre_tighten_away = min(e.get("put_away_bytes", 0) for e in watch_events[: first_tighten_idx + 1])
    post_tighten_away = max(e.get("put_away_bytes", 0) for e in watch_events[first_tighten_idx:])
    evicted_during_tighten_bytes = max(0, post_tighten_away - pre_tighten_away)
    in_memory_drop_during_tighten_bytes = max(0, pre_tighten_in_mem - post_tighten_in_mem)
else:
    pre_tighten_in_mem = 0
    post_tighten_in_mem = 0
    pre_tighten_away = 0
    post_tighten_away = 0
    evicted_during_tighten_bytes = 0
    in_memory_drop_during_tighten_bytes = 0
proof3_pass = (
    tighten_count >= 1
    and relax_count >= 1
    and cooldown_count >= 1
    and evicted_during_tighten_bytes > 0
    and in_memory_drop_during_tighten_bytes > 0
)

result = {
    "generated_at": datetime.now(timezone.utc).isoformat(),
    "host": os.uname().nodename,
    "abi_version": p1_sb.get("abi_version"),
    "machines": machines,
    "point_id": point_id,
    "proof_1_zero_drain_keep": {
        "pass": proof1_pass,
        "vmm_pids_before": pids_before,
        "vmm_pids_after": pids_after,
        "vmm_pids_unchanged": pids_before == pids_after,
        "zero_restarts": pids_before == pids_after,
        "zero_ebusy": zero_ebusy,
        "heartbeats": {
            "hot_1_before": hb1_before,
            "hot_1_after": hb1_after,
            "hot_2_before": hb2_before,
            "hot_2_after": hb2_after,
            "heartbeats_advanced": (hb1_after > hb1_before) and (hb2_after > hb2_before),
        },
        "keep_calls": {
            "to_256mib": p1_k256,
            "to_128mib_while_swapped": p1_k128,
            "to_4gib_relax": p1_k4g,
        },
        "uncontended_latency_us": uncontended_latency,
        "uncontended_under_1ms": uncontended_latency < 1000,
        "active_eviction_latencies_us": active_eviction_latencies,
        "all_latencies_us": all_latencies,
        "min_latency_us": min(all_latencies),
        "median_latency_us": median_latency,
        "max_latency_us": max(all_latencies),
        "all_under_10ms": all(us < 10_000 for us in all_latencies),
        "put_away_progression_bytes": {
            "before": put_away_before,
            "after_256mib": put_away_256,
            "after_128mib": put_away_128,
            "after_4gib": put_away_4g,
        },
        "status_before": p1_sb,
        "status_after_256mib": p1_s256,
        "status_after_128mib": p1_s128,
        "status_after_4gib": p1_s4g,
    },
    "proof_2_cow_attribution_and_audit": {
        "pass": proof2_pass,
        "shared_layer_count": len(shared_layers),
        "total_shared_cow_bytes": total_shared_cow_bytes,
        "total_unique_bytes": total_unique_bytes,
        "reconciliation_delta_bytes": rec.get("holds_vs_kernel_delta_bytes"),
        "region_count_drift": rec.get("region_count_drift"),
        "reconciliation": rec,
        "top_summary": p2_top,
        "layers_summary": p2_layers,
        "audit_drain_check": {
            "exit_code": audit_exit,
            "drain_ready": p2_audit.get("drain_ready"),
            "blocker_count": p2_audit.get("blocker_count"),
            "critical_count": p2_audit.get("critical_count"),
            "warning_count": p2_audit.get("warning_count"),
            "findings": p2_audit.get("findings", []),
        },
    },
    "proof_3_watch_hysteresis": {
        "pass": proof3_pass,
        "exit_code": watch_exit,
        "initial_keep_bytes": 768 * 1024 * 1024,
        "min_keep_bytes": 128 * 1024 * 1024,
        "psi_metric": "some",
        "event_count": len(watch_events),
        "tighten_count": tighten_count,
        "relax_count": relax_count,
        "transition_count": transition_count,
        "cooldown_count": cooldown_count,
        "pre_tighten_in_memory_peak_bytes": pre_tighten_in_mem,
        "post_tighten_in_memory_min_bytes": post_tighten_in_mem,
        "in_memory_drop_during_tighten_bytes": in_memory_drop_during_tighten_bytes,
        "pre_tighten_put_away_min_bytes": pre_tighten_away,
        "post_tighten_put_away_max_bytes": post_tighten_away,
        "evicted_during_tighten_bytes": evicted_during_tighten_bytes,
        "action_counts": action_counts,
        "events": watch_events,
    },
}

with open(out_path, "w", encoding="utf-8") as f:
    json.dump(result, f, indent=2)
    f.write("\n")

print(json.dumps({
    "proof_1_pass": proof1_pass,
    "proof_2_pass": proof2_pass,
    "proof_3_pass": proof3_pass,
    "uncontended_latency_us": uncontended_latency,
    "active_eviction_latencies_us": active_eviction_latencies,
    "median_latency_us": median_latency,
    "max_latency_us": max(all_latencies),
    "put_away_after_256mib": put_away_256,
    "put_away_after_128mib": put_away_128,
    "shared_layer_count": len(shared_layers),
    "total_shared_cow_bytes": total_shared_cow_bytes,
    "total_unique_bytes": total_unique_bytes,
    "reconciliation_delta_bytes": rec.get("holds_vs_kernel_delta_bytes"),
    "audit_exit": audit_exit,
    "watch_event_count": len(watch_events),
    "watch_actions": action_counts,
    "evicted_during_tighten_bytes": evicted_during_tighten_bytes,
    "in_memory_drop_during_tighten_bytes": in_memory_drop_during_tighten_bytes,
}, indent=2))

if not (proof1_pass and proof2_pass and proof3_pass):
    sys.exit(1)
PYEOF
ASSEMBLY_EXIT=$?
set -e

PROOF_WRITTEN=1
if [[ "$ASSEMBLY_EXIT" -ne 0 ]]; then
  echo "error: one or more proofs failed; see $RESULTS_PATH" >&2
  exit "$ASSEMBLY_EXIT"
fi
echo "[done] all 3 proofs passed; proof written to $RESULTS_PATH"
