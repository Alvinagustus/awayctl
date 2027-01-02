#!/usr/bin/env bash
set -euo pipefail

# What a pin lives through on the patched module, without and with `repin`:
# a worker restart, hibernate and wake, stop and start, and a reload of the module.
# Installs systemd/awayctl-repin.service for its second half and removes it again.
# Writes results/repin.json. Needs a host with no machine on it.
# Usage: PATCHED_KO=<virtax_host.ko> bench/prove_repin.sh

export PATH="$HOME/.local/bin:$PATH"
export VIRTAX_API="${VIRTAX_API:-$(ip route get 1.1.1.1 | sed -n 's/.* src \([^ ]*\).*/\1/p')}"
KEY_FILE="$HOME/virtax-one/.virtax-state/api-key"
if [[ -z "${VIRTAX_API_KEY:-}" && ! -f "$KEY_FILE" ]]; then
  echo "error: VIRTAX_API_KEY is unset and $KEY_FILE not found" >&2
  exit 1
fi
export VIRTAX_API_KEY="${VIRTAX_API_KEY:-$(cat "$KEY_FILE")}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PATCHED_KO="$(realpath "${PATCHED_KO:?set PATCHED_KO to the patched virtax_host.ko}")"
BUILT="${AWAYCTL:-$REPO_ROOT/target/release/awayctl}"
RESULTS_PATH="${RESULTS_PATH:-$REPO_ROOT/results/repin.json}"
AWAYCTL=/usr/local/bin/awayctl # where the service looks for it
UNIT=awayctl-repin.service

if [[ -e "$AWAYCTL" || -e /etc/systemd/system/$UNIT || -e /var/lib/awayctl/pins.json ]]; then
  echo "error: $AWAYCTL, $UNIT or saved pins are on this host already; this test installs and removes its own" >&2
  exit 1
fi
sudo "$BUILT" audit --drain-check > /dev/null || { echo "error: the host is not drained" >&2; exit 1; }

machine="" disk=""
json() { python3 -c 'import json,sys; print(json.load(sys.stdin)[sys.argv[1]])' "$1"; }

cleanup() {
  set +e
  sudo systemctl disable --now "$UNIT" 2> /dev/null
  [[ -z "$machine" ]] || { vx machine stop "$machine" --force; wait_phase stopped; vx machine remove "$machine"; }
  [[ -z "$disk" ]] || vx disk remove "$disk"
  sudo rm -f "/etc/systemd/system/$UNIT" "$AWAYCTL" /var/lib/awayctl/pins.json{,.lock}
  sudo rmdir /var/lib/awayctl
  sudo systemctl daemon-reload
} > /dev/null 2>&1
trap cleanup EXIT

wait_phase() {
  for _ in $(seq 60); do
    [[ "$(vx --json machine get "$machine" | json phase)" == "$1" ]] && return
    sleep 0.5
  done
  echo "error: $machine did not become $1" >&2
  return 1
}

region() { sudo "$AWAYCTL" priority "$machine" query --json | json region; }

restart_worker() { sudo systemctl restart virtax-worker; sleep 3; wait_phase running; }
hibernate_and_wake() { vx machine hibernate "$machine"; wait_phase hibernated; vx machine wake "$machine"; wait_phase running; }
stop_and_start() { vx machine stop "$machine" --force; wait_phase stopped; vx machine start "$machine"; wait_phase running; }
reload_module() {
  vx machine stop "$machine" --force
  wait_phase stopped
  for _ in $(seq 20); do sudo "$AWAYCTL" audit --drain-check > /dev/null && break; sleep 1; done
  sudo systemctl stop virtax-worker virtax-storage
  sudo rmmod virtax_host
  sudo insmod "$PATCHED_KO"
  sudo systemctl start virtax-storage virtax-worker
  for _ in $(seq 30); do vx machine start "$machine" && break; sleep 1; done
  wait_phase running
}

# Writes down the tier of the machine over and over, each with the time it was asked.
look_on() {
  while true; do
    printf '%s %s\n' "$(date +%s%3N)" "$(sudo "$AWAYCTL" priority "$machine" query --json 2> /dev/null | tr -d ' \n')"
    sleep 0.02
  done
}

# Lets an event happen and prints what became of the pin.
try_event() {
  local event="$1" service="$2" before looker
  before="$(region)"
  look_on > "$looks" &
  looker=$!
  "$event" > /dev/null 2>&1
  sleep 3
  kill "$looker"
  wait "$looker" 2> /dev/null || true
  python3 - "$event" "$service" "$before" "$looks" <<'PY' | tee -a "$events"
import json, sys
event, service, before, looks = sys.argv[1:]
seen = []
with open(looks, encoding="utf-8") as f:
    for line in f:
        at, _, answer = line.rstrip("\n").partition(" ")
        found = json.loads(answer) if answer.endswith("}") else {}
        seen.append((int(at), found.get("region"), found.get("priority")))
after, tier = next(look[1:] for look in reversed(seen) if look[1])
# From the last look that did not find the region to the first that found it pinned:
# the region was there without its pin for no longer than that.
there = [i for i, look in enumerate(seen) if look[1] == after]
pinned = [i for i in there if seen[i][2] == "pinned"]
if there == pinned and after == before:
    unpinned = 0
elif pinned:
    unpinned = seen[pinned[0]][0] - seen[max(there[0] - 1, 0)][0]
else:
    unpinned = None
print(json.dumps({"event": event, "service": service == "true", "region_before": before, "region_after": after,
                  "tier_after": tier, "unpinned_at_most_ms": unpinned, "looks": len(seen)}))
PY
}

events="$(mktemp)"
looks="$(mktemp)"
sudo install -m 755 "$BUILT" "$AWAYCTL"
base="$(vx --json disk list | python3 -c 'import json,sys; print(next(d["id"] for d in json.load(sys.stdin)["disks"] if d.get("name") == "spike-base" and d["ready"]))')"
disk="$(vx --json disk copy "$base" --name repin | json id)"
machine="$(vx --json machine create "$disk" --cpus 1 --memory 512M --name repin --command /bin/sh --wait -- -c "sleep 36000" | json id)"
wait_phase running

EVENTS=(restart_worker hibernate_and_wake stop_and_start reload_module)
for event in "${EVENTS[@]}"; do
  sudo "$AWAYCTL" pin "$machine" > /dev/null 2>&1
  try_event "$event" false
done

sudo "$AWAYCTL" pin "$machine" --save
sudo cp "$REPO_ROOT/systemd/$UNIT" /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now "$UNIT" 2> /dev/null
for event in "${EVENTS[@]}"; do try_event "$event" true; done

# Taken back, it stays off while the service runs.
sudo "$AWAYCTL" unpin "$machine"
sleep 3
after_unpin="$(sudo "$AWAYCTL" priority "$machine" query --json 2> /dev/null | json priority)"

python3 - "$RESULTS_PATH" "$events" "$after_unpin" "$(sha256sum "$PATCHED_KO" | cut -d' ' -f1)" "$(uname -r)" <<'PY'
import json, sys
from datetime import datetime, timezone
path, events, after_unpin, module, kernel = sys.argv[1:]
with open(events, encoding="utf-8") as f:
    events = [json.loads(line) for line in f]
lost = ("hibernate_and_wake", "stop_and_start", "reload_module")
passed = (
    all(e["tier_after"] == "pinned" for e in events if e["service"])
    and all(e["tier_after"] == ("normal" if e["event"] in lost else "pinned") for e in events if not e["service"])
    and after_unpin == "normal"
)
with open(path, "w", encoding="utf-8") as f:
    json.dump({"generated_at": datetime.now(timezone.utc).isoformat(), "kernel_release": kernel,
               "patched_ko_sha256": module, "passed": passed, "tier_after_unpin": after_unpin, "events": events}, f, indent=2)
    f.write("\n")
print("passed" if passed else "FAILED")
sys.exit(not passed)
PY
rm -f "$events" "$looks"
