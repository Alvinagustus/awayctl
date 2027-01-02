#!/bin/sh
# Runs inside VM-A: fills Redis with MB MiB of data, then times SAMPLES random
# GETs by one client, once at rest and once when /tmp/start_probe appears.
# Usage: redis_probe.sh MB SAMPLES
set -eu
mb=$1
samples=$2
value_bytes=1000
keys=$((mb * 1024 * 1024 / 1100)) # a value, its key and Redis's own bookkeeping

redis-server --save "" --appendonly no --daemonize yes > /dev/null
until redis-cli ping > /dev/null 2>&1; do sleep 0.1; done

awk -v keys="$keys" -v bytes="$value_bytes" 'BEGIN {
  value = sprintf("%" bytes "s", ""); gsub(/ /, "x", value)
  for (i = 0; i < keys; i++) printf "SET key:%012d %s\r\n", i, value
}' | redis-cli --pipe > /dev/null
[ "$(redis-cli dbsize)" = "$keys" ] || { echo "error: not every key was stored" >&2; exit 1; }

measure() {
  redis-cli config resetstat > /dev/null
  redis-benchmark -c 1 -n "$samples" -r "$keys" --csv GET key:__rand_int__ > /tmp/redis_bench.csv
  # A GET of a key that is not there would touch next to no memory.
  hits=$(redis-cli info stats | tr -d '\r' | sed -n 's/^keyspace_hits://p')
  [ "$hits" = "$samples" ] || { echo "error: $hits of $samples GETs found their key" >&2; exit 1; }
  # "test","rps","avg_latency_ms","min","p50","p95","p99","max"
  tail -1 /tmp/redis_bench.csv | tr -d '"' | awk -F, -v label="$1" -v samples="$samples" \
    '{ printf "%s p50_us=%.2f p99_us=%.2f max_us=%.2f samples=%d requests_per_second=%.2f\n", label, $5 * 1000, $7 * 1000, $8 * 1000, samples, $2 }'
}

measure BASELINE
touch /tmp/vma_ready
until [ -e /tmp/start_probe ]; do sleep 0.1; done
measure PRESSURE
