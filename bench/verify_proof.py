#!/usr/bin/env python3
"""Offline zero-dependency verifier for awayctl proof artifacts.

Verifies:
  - results/proof.json
  - results/proof_ab_kernel.json
  - results/proof_ab_paired.json
  - results/proof_ab_equal_ram.json
  - results/proof_redis.json
  - results/repin.json
  - results/proof_ab_paired_worker_0.1.21.json
  - results/proof_ab_equal_ram_worker_0.1.21.json
  - results/kernel_tests.log
  - results/kasan_lockdep.log
  - results/virtax_suite.log
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import re
import statistics
import sys
from collections import Counter
from pathlib import Path

SYMMETRIC_PRESSURE_MIN_BYTES = 536870912  # 512 MiB
MIN_BULK_PAGES_PER_PASS = 8.0
EXPECTED_ASSERTION_KEYS = (
    "stock_vma_evicted",
    "patched_vma_zero_away",
    "patched_vmb_absorbed_eviction",
    "patched_vmb_symmetric_pressure",
    "patched_bulk_eviction_batched",
    "patched_skips_pinned_gt_zero",
    "patched_features_eq_3",
    "patched_keep_source_kernel",
    "stock_keep_source_config",
    "dmesg_clean",
)
VIRTAX_COMMIT = "ffa62d95155b3dc170f036f0379750c07e4de904"  # v0.1.30
PATCH_PATH = Path(__file__).resolve().parent.parent / "patches" / "0001-tiered-eviction-and-away-stats.patch"
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")


def percentile(values: list[float], p: float) -> float:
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


def check(errors: list[str], condition: bool, msg: str) -> None:
    if not condition:
        errors.append(msg)


def approx_eq(a: float, b: float, tol: float = 0.02) -> bool:
    return math.isclose(float(a), float(b), rel_tol=0.0, abs_tol=tol)


def load_json(path: Path) -> dict:
    with path.open("r", encoding="utf-8") as f:
        data = json.load(f)
    if not isinstance(data, dict):
        raise ValueError(f"{path} root must be a JSON object")
    return data


def check_arm(errors: list[str], where: str, arm: dict) -> None:
    """The peak of each VM is that of the two samples it was taken from."""
    for vm in ("vm_a", "vm_b"):
        samples = [int(arm[vm][when]["away_bytes"]) for when in ("pre_probe", "post_probe")]
        check(errors, arm[vm]["away_bytes_peak_pressure"] == max(samples), f"{where} {vm}: the peak is not that of its samples {samples}")


def compute_pair_assertions(stock: dict, patched: dict, dmesg_clean: bool) -> dict[str, bool]:
    stock_vma_away = int(stock["vm_a"]["away_bytes_peak_pressure"])
    patched_vma_away = int(patched["vm_a"]["away_bytes_peak_pressure"])
    patched_vmb_away = int(patched["vm_b"]["away_bytes_peak_pressure"])
    delta = patched.get("away_stats_delta") or {}
    skips = int(delta.get("evict_skips_pinned", 0))
    evicted = int(delta.get("pages_evicted", 0))
    bulk_passes = int(delta.get("evict_passes_bulk", 0))
    pages_per_pass = (evicted / bulk_passes) if bulk_passes > 0 else 0.0
    features = int((patched.get("away_stats") or {}).get("features", 0))
    return {
        "stock_vma_evicted": stock_vma_away > 0,
        "patched_vma_zero_away": patched_vma_away == 0,
        "patched_vmb_absorbed_eviction": patched_vmb_away > 0,
        "patched_vmb_symmetric_pressure": patched_vmb_away >= SYMMETRIC_PRESSURE_MIN_BYTES,
        "patched_bulk_eviction_batched": pages_per_pass >= MIN_BULK_PAGES_PER_PASS,
        "patched_skips_pinned_gt_zero": skips > 0,
        "patched_features_eq_3": features == 3,
        "patched_keep_source_kernel": patched.get("keep_source") == "kernel",
        "stock_keep_source_config": stock.get("keep_source") == "config",
        "dmesg_clean": dmesg_clean is True,
    }


def verify_proof_json(path: Path) -> tuple[list[str], str]:
    errors: list[str] = []
    if not path.is_file():
        return [f"missing file: {path}"], "MISSING"

    d = load_json(path)
    p1 = d.get("proof_1_zero_drain_keep") or {}
    p2 = d.get("proof_2_cow_attribution_and_audit") or {}
    p3 = d.get("proof_3_watch_hysteresis") or {}
    cleanup = d.get("cleanup") or {}

    # Proof 1: zero-drain keep
    check(errors, p1.get("pass") is True, "proof_1.pass must be true")
    check(errors, p1.get("vmm_pids_unchanged") is True, "proof_1.vmm_pids_unchanged must be true")
    check(
        errors,
        p1.get("vmm_pids_before") == p1.get("vmm_pids_after") and bool(p1.get("vmm_pids_before")),
        "proof_1.vmm_pids_before must equal non-empty vmm_pids_after",
    )
    check(errors, p1.get("zero_restarts") is True, "proof_1.zero_restarts must be true")
    check(errors, p1.get("zero_ebusy") is True, "proof_1.zero_ebusy must be true")
    check(
        errors,
        (p1.get("heartbeats") or {}).get("heartbeats_advanced") is True,
        "proof_1.heartbeats.heartbeats_advanced must be true",
    )
    beats = p1.get("heartbeats") or {}
    for vm in ("hot_1", "hot_2"):
        check(errors, int(beats.get(f"{vm}_after", -1)) > int(beats.get(f"{vm}_before", 0)), f"proof_1 {vm} made no heartbeat")
    lats = [int(x) for x in (p1.get("all_latencies_us") or [])]
    check(errors, len(lats) >= 1, "proof_1.all_latencies_us must be non-empty")
    if lats:
        check(errors, min(lats) == p1.get("min_latency_us"), "proof_1.min_latency_us mismatch")
        check(errors, max(lats) == p1.get("max_latency_us"), "proof_1.max_latency_us mismatch")
        check(
            errors,
            approx_eq(float(statistics.median(lats)), float(p1.get("median_latency_us", -1)), 0.5),
            "proof_1.median_latency_us mismatch",
        )
        check(errors, p1.get("uncontended_latency_us") == lats[0], "proof_1.uncontended_latency_us is not the first latency")
        check(errors, max(lats) < 10000, f"proof_1 max latency {max(lats)} us >= 10000 us")
    check(
        errors,
        int(p1.get("uncontended_latency_us", 10000)) < 1000,
        "proof_1.uncontended_latency_us must be < 1000 us",
    )

    # Proof 2: CoW attribution and audit
    check(errors, p2.get("pass") is True, "proof_2.pass must be true")
    check(errors, int(p2.get("shared_layer_count", 0)) >= 1, "proof_2.shared_layer_count must be >= 1")
    check(errors, int(p2.get("total_shared_cow_bytes", 0)) > 0, "proof_2.total_shared_cow_bytes must be > 0")
    rec = p2.get("reconciliation") or {}
    recomputed_delta = int(rec.get("dedup_holds_bytes", -1)) - int(rec.get("kernel_total_bytes", -2))
    check(errors, recomputed_delta == 0, f"proof_2 holds_vs_kernel_delta={recomputed_delta} != 0")
    check(errors, int(rec.get("holds_vs_kernel_delta_bytes", -1)) == 0, "proof_2 reconciliation delta field != 0")
    check(errors, int(p2.get("reconciliation_delta_bytes", -1)) == 0, "proof_2 top reconciliation_delta_bytes != 0")
    recomputed_drift = int(rec.get("kernel_regions", -1)) - int(rec.get("listed_regions", -2))
    check(errors, recomputed_drift == 0, f"proof_2 region_count_drift={recomputed_drift} != 0")
    audit_live = p2.get("audit_drain_check") or {}
    check(errors, audit_live.get("exit_code") == 2, "proof_2 live audit_drain_check.exit_code must be 2")
    check(errors, int(audit_live.get("blocker_count", 0)) > 0, "proof_2 live audit must report blockers > 0")

    # Proof 3: watch hysteresis
    check(errors, p3.get("pass") is True, "proof_3.pass must be true")
    tighten = int(p3.get("tighten_count", 0))
    relax = int(p3.get("relax_count", 0))
    cooldown = int(p3.get("cooldown_count", 0))
    check(errors, tighten >= 1, "proof_3.tighten_count must be >= 1")
    check(errors, relax >= 1, "proof_3.relax_count must be >= 1")
    check(errors, cooldown >= 1, "proof_3.cooldown_count must be >= 1")
    check(
        errors,
        int(p3.get("transition_count", -1)) == tighten + relax,
        "proof_3.transition_count must equal tighten_count + relax_count",
    )
    check(
        errors,
        int(p3.get("in_memory_drop_during_tighten_bytes", 0)) > 0,
        "proof_3.in_memory_drop_during_tighten_bytes must be > 0",
    )
    check(
        errors,
        int(p3.get("evicted_during_tighten_bytes", 0)) > 0,
        "proof_3.evicted_during_tighten_bytes must be > 0",
    )
    check(
        errors,
        len(p3.get("events") or []) == int(p3.get("event_count", -1)),
        "proof_3 events length must match event_count",
    )

    # The counts and byte totals above, from the events themselves.
    events = p3.get("events") or []
    actions = Counter(e["action"] for e in events)
    for name, told in (("tighten", tighten), ("relax", relax), ("cooldown", cooldown)):
        check(errors, actions[name] == told, f"proof_3.{name}_count is {told}, its events say {actions[name]}")
    steps = [i for i, e in enumerate(events) if e["action"] == "tighten"]
    if steps:
        before, after = events[: steps[0] + 1], events[steps[0] :]
        drop = max(e["in_memory_bytes"] for e in before) - min(e["in_memory_bytes"] for e in after)
        evicted = max(e["put_away_bytes"] for e in after) - min(e["put_away_bytes"] for e in before)
        check(errors, drop == p3.get("in_memory_drop_during_tighten_bytes"), f"proof_3 in_memory drop is {drop} B in its events")
        check(errors, evicted == p3.get("evicted_during_tighten_bytes"), f"proof_3 evicted is {evicted} B in its events")

    # Cleanup
    check(errors, cleanup.get("restore_exit_code") == 0, "cleanup.restore_exit_code must be 0")
    check(errors, cleanup.get("audit_exit_code") == 0, "cleanup.audit_exit_code must be 0")
    check(errors, cleanup.get("drain_ready") is True, "cleanup.drain_ready must be true")
    check(errors, cleanup.get("blocker_count") == 0, "cleanup.blocker_count must be 0")
    check(errors, cleanup.get("remaining_regions") == 0, "cleanup.remaining_regions must be 0")
    check(errors, cleanup.get("remaining_put_away_bytes") == 0, "cleanup.remaining_put_away_bytes must be 0")

    detail = (
        f"keep_uncontended={p1.get('uncontended_latency_us')}us, "
        f"cow_delta={recomputed_delta}B, "
        f"watch={tighten}T/{relax}R/{cooldown}C, "
        f"drain_ready={cleanup.get('drain_ready')}"
    )
    return errors, detail


def verify_single_ab(path: Path) -> tuple[list[str], str]:
    errors: list[str] = []
    if not path.is_file():
        return [f"missing file: {path}"], "MISSING"

    d = load_json(path)
    stock = d.get("stock") or {}
    patched = d.get("patched") or {}
    dmesg_clean = d.get("dmesg_clean") is True

    check(errors, d.get("all_assertions_passed") is True, "all_assertions_passed must be true")
    check(errors, dmesg_clean, "dmesg_clean must be true")
    check(errors, bool(d.get("virtax_version")), "virtax_version must be present")
    stock_sha = str(d.get("stock_ko_sha256", ""))
    patched_sha = str(d.get("patched_ko_sha256", ""))
    check(errors, bool(HEX64_RE.match(stock_sha)), f"invalid stock_ko_sha256: {stock_sha!r}")
    check(errors, bool(HEX64_RE.match(patched_sha)), f"invalid patched_ko_sha256: {patched_sha!r}")
    check(errors, stock_sha != patched_sha, "stock_ko_sha256 and patched_ko_sha256 must differ")

    check_modules(errors, d)
    for arm in (stock, patched):
        check_arm(errors, str(arm.get("mode")), arm)

    recomputed = compute_pair_assertions(stock, patched, dmesg_clean)
    stored = d.get("assertions") or {}
    for key in EXPECTED_ASSERTION_KEYS:
        check(errors, stored.get(key) is True, f"stored assertion '{key}' is not true")
        check(errors, recomputed[key] is True, f"recomputed assertion '{key}' failed")

    summary = d.get("summary") or {}
    stock_p99 = float(stock["vm_a"]["latency_under_pressure"]["p99_us"])
    patched_p99 = float(patched["vm_a"]["latency_under_pressure"]["p99_us"])
    ratio = (stock_p99 / patched_p99) if patched_p99 > 0 else 0.0
    delta = patched.get("away_stats_delta") or {}
    ppp = (
        int(delta["pages_evicted"]) / int(delta["evict_passes_bulk"])
        if int(delta.get("evict_passes_bulk", 0)) > 0
        else 0.0
    )

    check(
        errors,
        summary.get("stock_vma_away_bytes") == stock["vm_a"]["away_bytes_peak_pressure"],
        "summary.stock_vma_away_bytes mismatch",
    )
    check(
        errors,
        summary.get("patched_vma_away_bytes") == patched["vm_a"]["away_bytes_peak_pressure"],
        "summary.patched_vma_away_bytes mismatch",
    )
    check(
        errors,
        summary.get("patched_vmb_away_bytes") == patched["vm_b"]["away_bytes_peak_pressure"],
        "summary.patched_vmb_away_bytes mismatch",
    )
    check(
        errors,
        approx_eq(float(summary.get("stock_vma_pressure_p99_us", -1)), stock_p99, 0.01),
        "summary.stock_vma_pressure_p99_us mismatch",
    )
    check(
        errors,
        approx_eq(float(summary.get("patched_vma_pressure_p99_us", -1)), patched_p99, 0.01),
        "summary.patched_vma_pressure_p99_us mismatch",
    )
    if "p99_improvement_ratio" in summary:
        check(
            errors,
            approx_eq(float(summary["p99_improvement_ratio"]), ratio, 0.01),
            f"summary.p99_improvement_ratio mismatch ({summary['p99_improvement_ratio']} vs {ratio:.4f})",
        )
    check(
        errors,
        approx_eq(float(summary.get("patched_pages_per_bulk_pass", -1)), ppp, 0.02),
        "summary.patched_pages_per_bulk_pass mismatch",
    )

    detail = (
        f"ver={d.get('virtax_version')}, order={d.get('order')}, "
        f"p99={stock_p99:.2f}->{patched_p99:.2f}us ({ratio:.1f}x), "
        f"vma_away={patched['vm_a']['away_bytes_peak_pressure']}B, bulk={ppp:.2f} pg/pass"
    )
    return errors, detail


def verify_paired_ab(path: Path, min_pairs: int, single_doc: dict | None) -> tuple[list[str], str]:
    errors: list[str] = []
    if not path.is_file():
        return [f"missing file: {path}"], "MISSING"

    d = load_json(path)
    pairs = d.get("pairs") or []
    pairs_total = int(d.get("pairs_total", -1))

    check(errors, d.get("all_pairs_passed") is True, "all_pairs_passed must be true")
    check(errors, bool(d.get("virtax_target")), "virtax_target must be non-empty")
    check(errors, bool(d.get("kernel_release")), "kernel_release must be non-empty")
    stock_sha = str(d.get("stock_ko_sha256", ""))
    patched_sha = str(d.get("patched_ko_sha256", ""))
    check(errors, bool(HEX64_RE.match(stock_sha)), f"invalid stock_ko_sha256: {stock_sha!r}")
    check(errors, bool(HEX64_RE.match(patched_sha)), f"invalid patched_ko_sha256: {patched_sha!r}")
    check(errors, stock_sha != patched_sha, "stock_ko_sha256 and patched_ko_sha256 must differ")

    check_modules(errors, d)

    if single_doc is not None:
        for arm in ("stock", "patched"):
            check(errors, bool(pairs) and single_doc.get(arm) == pairs[0].get(arm), f"proof_ab_kernel.json {arm} is not that of pair 1")
        check(
            errors,
            single_doc.get("stock_ko_sha256") == stock_sha,
            "proof_ab_kernel.json stock_ko_sha256 does not match proof_ab_paired.json",
        )
        check(
            errors,
            single_doc.get("patched_ko_sha256") == patched_sha,
            "proof_ab_kernel.json patched_ko_sha256 does not match proof_ab_paired.json",
        )
        check(
            errors,
            single_doc.get("virtax_version") == d.get("virtax_target"),
            "proof_ab_kernel.json virtax_version does not match proof_ab_paired.json virtax_target",
        )

    check(errors, pairs_total == len(pairs), f"pairs_total ({pairs_total}) != len(pairs) ({len(pairs)})")
    check(errors, pairs_total >= min_pairs, f"pairs_total ({pairs_total}) < required {min_pairs}")
    check(errors, pairs_total % 2 == 0, f"pairs_total ({pairs_total}) must be even")

    sf_ratios: list[float] = []
    pf_ratios: list[float] = []
    metrics: dict[str, list[float]] = {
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
    passed_count = 0

    for expected_idx, pair in enumerate(pairs, start=1):
        idx = pair.get("pair_index")
        order = pair.get("order")
        stock = pair.get("stock") or {}
        patched = pair.get("patched") or {}
        dmesg_clean = pair.get("dmesg_clean") is True
        prefix = f"pair[{expected_idx}]"

        check(errors, idx == expected_idx, f"{prefix}.pair_index={idx} != {expected_idx}")
        check(errors, order in ("stock_first", "patched_first"), f"{prefix}.order invalid: {order!r}")
        check(errors, pair.get("all_assertions_passed") is True, f"{prefix}.all_assertions_passed must be true")
        check(errors, dmesg_clean, f"{prefix}.dmesg_clean must be true")

        for arm in ("stock", "guard", "patched"):
            if arm in pair:
                check_arm(errors, f"{prefix} {arm}", pair[arm])

        recomputed = compute_pair_assertions(stock, patched, dmesg_clean)
        stored = pair.get("assertions") or {}
        for key in EXPECTED_ASSERTION_KEYS:
            check(errors, stored.get(key) is True, f"{prefix}.assertions.{key} must be true")
            check(errors, recomputed[key] is True, f"{prefix} recomputed assertion '{key}' failed")

        if all(recomputed.values()) and pair.get("all_assertions_passed") is True:
            passed_count += 1

        stock_p99 = float(stock["vm_a"]["latency_under_pressure"]["p99_us"])
        patched_p99 = float(patched["vm_a"]["latency_under_pressure"]["p99_us"])
        ratio = (stock_p99 / patched_p99) if patched_p99 > 0 else 0.0
        check(
            errors,
            approx_eq(float(pair.get("p99_improvement_ratio", -1)), ratio, 0.01),
            f"{prefix}.p99_improvement_ratio mismatch ({pair.get('p99_improvement_ratio')} vs {ratio:.4f})",
        )

        stock_vma_away = int(stock["vm_a"]["away_bytes_peak_pressure"])
        patched_vma_away = int(patched["vm_a"]["away_bytes_peak_pressure"])
        stock_vmb_away = int(stock["vm_b"]["away_bytes_peak_pressure"])
        patched_vmb_away = int(patched["vm_b"]["away_bytes_peak_pressure"])
        check(errors, patched_vma_away == 0, f"{prefix} patched VM-A away bytes={patched_vma_away} != 0")
        check(
            errors,
            patched_vmb_away >= SYMMETRIC_PRESSURE_MIN_BYTES,
            f"{prefix} patched VM-B away bytes={patched_vmb_away} < 512 MiB",
        )

        delta = patched.get("away_stats_delta") or {}
        evicted = int(delta.get("pages_evicted", 0))
        bulk_passes = int(delta.get("evict_passes_bulk", 0))
        ppp = (evicted / bulk_passes) if bulk_passes > 0 else 0.0
        check(
            errors,
            ppp >= MIN_BULK_PAGES_PER_PASS,
            f"{prefix} bulk pages/pass={ppp:.2f} < {MIN_BULK_PAGES_PER_PASS}",
        )

        metrics["stock_vma_p99_us"].append(stock_p99)
        metrics["patched_vma_p99_us"].append(patched_p99)
        metrics["p99_speedup_ratio"].append(round(ratio, 4))
        metrics["stock_vma_away_bytes"].append(float(stock_vma_away))
        metrics["patched_vma_away_bytes"].append(float(patched_vma_away))
        metrics["stock_vmb_away_bytes"].append(float(stock_vmb_away))
        metrics["patched_vmb_away_bytes"].append(float(patched_vmb_away))
        metrics["patched_bulk_pages_per_pass"].append(round(ppp, 4))
        metrics["stock_host_in_memory_bytes"].append(float(stock["host_mid"]["in_memory"]))
        metrics["patched_host_in_memory_bytes"].append(float(patched["host_mid"]["in_memory"]))

        if order == "stock_first":
            sf_ratios.append(round(ratio, 4))
        elif order == "patched_first":
            pf_ratios.append(round(ratio, 4))

    check(errors, d.get("stock_first_pairs") == len(sf_ratios), "stock_first_pairs count mismatch")
    check(errors, d.get("patched_first_pairs") == len(pf_ratios), "patched_first_pairs count mismatch")
    check(errors, len(sf_ratios) == len(pf_ratios) and len(sf_ratios) > 0, "pair order must be balanced")

    summary = d.get("summary") or {}
    for metric_name, values in metrics.items():
        if not values:
            errors.append(f"empty metric series: {metric_name}")
            continue
        sec = summary.get(metric_name) or {}
        expected = {
            "median": float(statistics.median(values)),
            "min": float(min(values)),
            "max": float(max(values)),
            "p95": percentile(values, 95),
        }
        tol = 0.5 if metric_name.endswith("_bytes") else 0.02
        for stat_key, exp_val in expected.items():
            got = sec.get(stat_key)
            check(
                errors,
                got is not None and approx_eq(float(got), exp_val, tol),
                f"summary.{metric_name}.{stat_key} mismatch (got={got}, expected={exp_val:.4f})",
            )

    if sf_ratios:
        exp_sf = float(statistics.median(sf_ratios))
        check(
            errors,
            approx_eq(float(summary.get("stock_first_median_ratio", -1)), exp_sf, 0.02),
            f"summary.stock_first_median_ratio mismatch (got={summary.get('stock_first_median_ratio')}, expected={exp_sf:.4f})",
        )
    if pf_ratios:
        exp_pf = float(statistics.median(pf_ratios))
        check(
            errors,
            approx_eq(float(summary.get("patched_first_median_ratio", -1)), exp_pf, 0.02),
            f"summary.patched_first_median_ratio mismatch (got={summary.get('patched_first_median_ratio')}, expected={exp_pf:.4f})",
        )

    med_ratio = float(statistics.median(metrics["p99_speedup_ratio"])) if metrics["p99_speedup_ratio"] else 0.0
    med_sf = float(statistics.median(sf_ratios)) if sf_ratios else 0.0
    med_pf = float(statistics.median(pf_ratios)) if pf_ratios else 0.0
    med_ppp = float(statistics.median(metrics["patched_bulk_pages_per_pass"])) if metrics["patched_bulk_pages_per_pass"] else 0.0
    detail = (
        f"ver={d.get('virtax_target')}, {passed_count}/{pairs_total} pairs "
        f"({len(sf_ratios)}sf/{len(pf_ratios)}pf), "
        f"median={med_ratio:.1f}x (sf={med_sf:.1f}x, pf={med_pf:.1f}x), "
        f"bulk={med_ppp:.2f} pg/pass"
    )
    return errors, detail


def check_summary(errors: list[str], summary: dict, key: str, values: list[float]) -> None:
    told = summary.get(key) or {}
    for name, value in (
        ("median", statistics.median(values)),
        ("min", min(values)),
        ("max", max(values)),
        ("p95", percentile(values, 95)),
    ):
        check(errors, approx_eq(told.get(name, -1), value), f"summary {key}.{name} mismatch")


def verify_guard(d: dict) -> tuple[list[str], str]:
    """The arm that ran `awayctl guard` on the stock module, recomputed from its raw runs."""
    errors: list[str] = []
    pairs = d.get("pairs") or []
    p99, ratios, most_away, cpu, away, away_b, held, passes = ([] for _ in range(8))
    for index, pair in enumerate(pairs, start=1):
        guard = pair.get("guard") or {}
        if not guard:
            return [f"pair {index} has no guard arm"], "MISSING"
        vm_a, vm_b, ran = guard["vm_a"], guard["vm_b"], guard["guard"]
        check(errors, guard.get("keep_source") == "config", f"pair {index}: guard did not run on the stock module")
        check(errors, guard.get("away_stats") is None, f"pair {index}: guard's module has AWAY_STATS")
        check(errors, vm_a["away_bytes_peak_pressure"] == 0, f"pair {index}: guard let VM-A's memory go")
        check(
            errors,
            vm_b["away_bytes_peak_pressure"] >= SYMMETRIC_PRESSURE_MIN_BYTES,
            f"pair {index}: VM-B was under too little pressure in the guard arm",
        )
        check(errors, ran.get("end") == "stopped" and ran.get("passes", 0) > 0, f"pair {index}: guard did not run to its stop")
        check(
            errors,
            abs(guard["host_mid"]["in_memory"] - d["keep_bytes"]) <= d["keep_bytes"] * 0.05,
            f"pair {index}: the guard host's memory is not near keep",
        )
        away.append(int(vm_a["away_bytes_peak_pressure"]))
        own = float(vm_a["latency_under_pressure"]["p99_us"])
        p99.append(own)
        ratios.append(float(pair["stock"]["vm_a"]["latency_under_pressure"]["p99_us"]) / own)
        most_away.append(int(ran["most_away_bytes"]))
        away_b.append(int(vm_b["away_bytes_peak_pressure"]))
        held.append(int(guard["host_mid"]["in_memory"]))
        passes.append(int(ran["mean_pass_us"]))
        check(errors, all((pair.get("guard_assertions") or {"": False}).values()), f"pair {index}: a guard assertion is not true")
        cpu.append(100.0 * ran["cpu_ms"] / ran["elapsed_ms"])
    summary = d.get("summary") or {}
    for key, values in (
        ("guard_vma_p99_us", p99),
        ("guard_p99_speedup_ratio", ratios),
        ("guard_most_away_between_passes_bytes", most_away),
        ("guard_cpu_percent_of_one", cpu),
        ("guard_vma_away_bytes", away),
        ("guard_vmb_away_bytes", away_b),
        ("guard_host_in_memory_bytes", held),
        ("guard_mean_pass_us", passes),
    ):
        check_summary(errors, summary, key, values)
    detail = (
        f"p99={statistics.median(p99):.2f}us, {statistics.median(ratios):.1f}x below stock, "
        f"vma_away={max(away)}B, cpu={statistics.median(cpu):.0f}% of one"
    )
    return errors, detail


def verify_equal_ram(d: dict) -> tuple[list[str], str]:
    """Both modules had room for the pinned VM under the same keep, and both kept to it."""
    errors: list[str] = []
    keep = int(d.get("keep_bytes") or 0)
    check(errors, keep >= 768 << 20, f"keep_bytes {keep} leaves no room for the pinned VM")
    for pair in d.get("pairs") or []:
        for mode in ("stock", "patched"):
            held = int(pair[mode]["host_mid"]["in_memory"])
            off = abs(held - keep) / keep if keep else 1.0
            check(errors, off <= 0.05, f"pair {pair.get('pair_index')} {mode}: host held {held} B, not within 5% of keep")
    return errors, "every host held keep, within 5%"


def verify_redis(d: dict) -> tuple[list[str], str]:
    """Requests per second of the Redis in VM-A, recomputed from the raw runs."""
    errors: list[str] = []
    check(errors, d.get("workload") == "redis", f"workload is {d.get('workload')!r}, not 'redis'")
    summary = d.get("summary") or {}
    medians = {}
    for arm in ("stock", "guard", "patched"):
        rates = [float(p[arm]["vm_a"]["latency_under_pressure"]["requests_per_second"]) for p in d["pairs"]]
        medians[arm] = statistics.median(rates)
        check_summary(errors, summary, f"{arm}_requests_per_second", rates)
    for index, pair in enumerate(d["pairs"], start=1):
        stock, patched = (pair[arm]["vm_a"]["latency_under_pressure"]["requests_per_second"] for arm in ("stock", "patched"))
        check(errors, patched > stock, f"pair {index}: the pinned Redis answered no faster ({patched}) than the stock one ({stock})")
    return errors, ", ".join(f"{arm}={rate:.0f} requests/s" for arm, rate in medians.items())


MOST_UNPINNED_MS = 2000  # `repin --watch` looks every second

# The events that give a VM another region, and with it another tier.
LOSES_THE_PIN = {"restart_worker": False, "hibernate_and_wake": True, "stop_and_start": True, "reload_module": True}


def verify_repin(path: Path, patched_sha: str | None) -> tuple[list[str], str]:
    """A pin is lost where the README says so, and `repin` brings each one back."""
    errors: list[str] = []
    if not path.is_file():
        return [f"missing file: {path}"], "MISSING"
    d = load_json(path)
    check(errors, d.get("passed") is True, "passed must be true")
    check(errors, d.get("patched_ko_sha256") == patched_sha, "repin.json ran on another module than proof_ab_paired.json")
    check(errors, d.get("tier_after_unpin") == "normal", "the VM was pinned again after unpin")
    waits = []
    for service in (False, True):
        events = {e["event"]: e for e in d.get("events") or [] if e["service"] is service}
        check(errors, len(d.get("events") or []) == 2 * len(LOSES_THE_PIN), "an event is missing or there twice")
        check(errors, events.keys() == LOSES_THE_PIN.keys(), f"service={service}: events are {sorted(events)}")
        for name, event in events.items():
            loses = LOSES_THE_PIN.get(name, False)
            moved = event["region_before"] != event["region_after"]
            check(errors, moved is loses, f"{name}, service={service}: region changed is {moved}")
            tier = "normal" if loses and not service else "pinned"
            check(errors, event["tier_after"] == tier, f"{name}, service={service}: tier is {event['tier_after']}, not {tier}")
            if service:
                unpinned = event["unpinned_at_most_ms"]
                check(errors, unpinned is not None and 0 <= unpinned <= MOST_UNPINNED_MS, f"{name}: without its pin for {unpinned} ms")
                check(errors, event["looks"] > 50, f"{name}: looked at only {event['looks']} times")
                waits.append(unpinned or 0)
    return errors, f"{len(waits)} events, unpinned for at most {max(waits, default=0)} ms"


def verify_same_modules(d: dict, other: dict, other_name: str) -> tuple[list[str], str]:
    errors: list[str] = []
    for key in ("stock_ko_sha256", "patched_ko_sha256"):
        check(errors, d.get(key) == other.get(key), f"{key} is not that of {other_name}")
    return errors, f"the same two as {other_name}"


def check_modules(errors: list[str], d: dict) -> None:
    """Both modules were built from one virtax commit, the patched one with the patch committed here."""
    check(errors, d.get("virtax_commit") == VIRTAX_COMMIT, f"virtax_commit is {d.get('virtax_commit')}, not that of v0.1.30")
    # Line endings as the repository stores them, whatever a checkout made of them.
    patch = PATCH_PATH.read_bytes().replace(b"\r\n", b"\n")
    check(
        errors,
        d.get("patch_sha256") == hashlib.sha256(patch).hexdigest(),
        f"patch_sha256 is not that of {PATCH_PATH.name}: the proof is of another patch",
    )


def verify_suite_log(path: Path) -> tuple[list[str], str]:
    """Virtax's own tests end alike on both modules, and the totals are those of the list."""
    errors: list[str] = []
    text = path.read_text(encoding="utf-8")
    both = re.findall(r"^ok ok \S+$", text, re.M)
    added = re.findall(r"^ok \S+$", text, re.M)
    check(errors, "FAILED" not in text and "?" not in text, "a test failed or has no result")
    totals = {}
    for module in ("stock", "patched"):
        section = text.split(f"== {module}: module", 1)[1].split("\n==", 1)[0]
        results = re.findall(r"test result: ok\. (\d+) passed; 0 failed;", section)
        check(errors, len(results) == 2, f"{module}: not every run passed")
        totals[module] = sum(map(int, results))
    check(errors, totals["stock"] == len(both), f"stock passed {totals['stock']} tests, {len(both)} are listed")
    check(errors, totals["patched"] == len(both) + len(added), f"patched passed {totals['patched']}, {len(both)} + {len(added)} are listed")
    return errors, f"{len(both)} tests alike on both modules, {len(added)} of the patch"


def verify_kernel_tests_log(path: Path, tests: list[str]) -> tuple[list[str], str]:
    errors: list[str] = []
    if not path.is_file():
        return [f"missing file: {path}"], "MISSING"

    text = path.read_text(encoding="utf-8")
    m = re.search(r"test result:\s+ok\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;", text)
    check(errors, m is not None, "missing 'test result: ok. N passed; M failed;' summary line")
    passed = int(m.group(1)) if m else 0
    failed = int(m.group(2)) if m else -1
    check(errors, passed == len(tests), f"expected {len(tests)} passed kernel tests, got {passed}")
    check(errors, failed == 0, f"expected 0 failed kernel tests, got {failed}")

    test_starts = re.findall(r"^test\s+(away::\S+)\s+\.\.\.\s+", text, re.M)
    ok_markers = re.findall(r"(?:^test\s+away::\S+\s+\.\.\.\s+ok$|^ok$)", text, re.M)
    failed_lines = re.findall(r"\bFAILED\b", text)
    check(errors, sorted(test_starts) == sorted(tests), f"tests in log are not those of kernel_tests.txt: {test_starts}")
    check(errors, len(ok_markers) == len(tests), f"expected {len(tests)} ok test outcomes in log, found {len(ok_markers)}")
    check(errors, len(failed_lines) == 0, f"found FAILED markers in log: {len(failed_lines)}")

    detail = f"{passed}/{len(tests)} passed, {failed} failed"
    return errors, detail


KASAN_LOCKDEP_OPTIONS = (
    "KASAN",
    "KASAN_GENERIC",
    "KASAN_INLINE",
    "PROVE_LOCKING",
    "DEBUG_ATOMIC_SLEEP",
    "DEBUG_VM",
    "DEBUG_LIST",
)
KASAN_LOCKDEP_SPLAT_RE = re.compile(
    r"BUG:\s*KASAN"
    r"|WARNING:"
    r"|possible circular locking dependency"
    r"|inconsistent lock state"
    r"|sleeping function called from invalid context"
    r"|Oops:"
    r"|Kernel panic"
    r"|\bBUG:"
    r"|Call Trace:",
    re.IGNORECASE,
)


def verify_kasan_lockdep_log(path: Path, tests: list[str]) -> tuple[list[str], str]:
    errors: list[str] = []
    if not path.is_file():
        return [f"missing file: {path}"], "MISSING"

    text = path.read_text(encoding="utf-8")
    has_kasan = re.search(r"KernelAddressSanitizer initialized", text) is not None
    has_lockdep = re.search(r"Lock dependency validator:\s+Copyright", text) is not None
    check(errors, has_kasan, "missing KASAN initialization banner")
    check(errors, has_lockdep, "missing lockdep initialization banner")
    for option in KASAN_LOCKDEP_OPTIONS:
        check(errors, f"awayctl-kasan: config CONFIG_{option}=y" in text, f"CONFIG_{option}=y is not in the log")
    check(errors, re.search(r"awayctl-kasan: loaded virtax_host\b", text) is not None, "missing module load confirmation")
    check(errors, "awayctl-kasan: unloaded" in text, "missing module unload confirmation")
    check(errors, "awayctl-kasan: lockdep still on: 1" in text, "lockdep turned itself off during the run")
    for kind in ("asan", "lockdep"):
        used = re.search(rf"awayctl-kasan: module uses (\d+) {kind} symbols", text)
        check(errors, used is not None and int(used.group(1)) > 0, f"the module was not built with {kind} instrumentation")

    m = re.search(r"test result:\s+ok\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;", text)
    check(errors, m is not None, "missing 'test result: ok. N passed; M failed;' summary line")
    passed = int(m.group(1)) if m else 0
    failed = int(m.group(2)) if m else -1
    check(errors, passed == len(tests), f"expected {len(tests)} passed KASAN/lockdep tests, got {passed}")
    check(errors, failed == 0, f"expected 0 failed KASAN/lockdep tests, got {failed}")

    test_starts = re.findall(r"^test\s+(away::\S+)\s+\.\.\.\s+", text, re.M)
    # On the serial console a kernel line can follow an "ok" before its newline does.
    ok_markers = re.findall(r"^(?:test\s+away::\S+\s+\.\.\.\s+)?ok(?:\[\s*\d+\.\d+\] .*)?$", text, re.M)
    failed_lines = re.findall(r"\bFAILED\b", text)
    check(errors, sorted(test_starts) == sorted(tests), f"tests in log are not those of kernel_tests.txt: {test_starts}")
    check(errors, len(ok_markers) == len(tests), f"expected {len(tests)} ok test outcomes in log, found {len(ok_markers)}")
    check(errors, len(failed_lines) == 0, f"found FAILED markers in log: {len(failed_lines)}")

    splats = KASAN_LOCKDEP_SPLAT_RE.findall(text)
    check(errors, len(splats) == 0, f"found {len(splats)} KASAN/lockdep/BUG/Oops splat markers: {splats[:5]}")
    check(errors, "awayctl-kasan: kernel error lines: 0" in text, "missing 'kernel error lines: 0' marker")

    ver_m = re.search(r"awayctl-kasan: running\s+(\S+)", text)
    kver = ver_m.group(1) if ver_m else "unknown"
    detail = f"{kver}, KASAN={'ok' if has_kasan else 'MISSING'}, lockdep={'ok' if has_lockdep else 'MISSING'}, {passed}/{len(tests)} passed, {len(splats)} splats"
    return errors, detail


def print_table(rows: list[tuple[str, str, str]]) -> None:
    headers = ("Artifact", "Status", "Details")
    w0 = max(len(headers[0]), *(len(r[0]) for r in rows))
    w1 = max(len(headers[1]), *(len(r[1]) for r in rows))
    w2 = max(len(headers[2]), *(len(r[2]) for r in rows))
    sep = f"+-{'-' * w0}-+-{'-' * w1}-+-{'-' * w2}-+"
    print(sep)
    print(f"| {headers[0]:<{w0}} | {headers[1]:<{w1}} | {headers[2]:<{w2}} |")
    print(sep)
    for art, status, detail in rows:
        print(f"| {art:<{w0}} | {status:<{w1}} | {detail:<{w2}} |")
    print(sep)


def main() -> int:
    repo_root = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description="Offline verifier for awayctl proof artifacts.")
    parser.add_argument(
        "--results-dir",
        type=Path,
        default=repo_root / "results",
        help="Path to results directory (default: <repo>/results)",
    )
    parser.add_argument(
        "--min-pairs",
        type=int,
        default=6,
        help="Minimum even number of pairs required in proof_ab_paired.json (default: 6)",
    )
    args = parser.parse_args()
    rdir: Path = args.results_dir
    tests = (repo_root / "bench" / "kernel_tests.txt").read_text(encoding="utf-8").split()

    rows: list[tuple[str, str, str]] = []
    all_errors: dict[str, list[str]] = {}

    def report(name: str, verify, *given) -> None:
        # A file that is broken or lacks a field fails; it does not end the check of the others.
        try:
            errors, detail = verify(*given)
        except (OSError, ValueError, KeyError, TypeError, AttributeError, IndexError, ZeroDivisionError, statistics.StatisticsError) as err:
            errors, detail = [f"cannot be checked: {type(err).__name__}: {err}"], "UNREADABLE"
        rows.append((name, "FAIL" if errors else "PASS", detail))
        if errors:
            all_errors[name.strip()] = errors

    def paired(name: str) -> dict:
        return load_json(rdir / name)

    report("proof.json", verify_proof_json, rdir / "proof.json")
    report("proof_ab_kernel.json", verify_single_ab, rdir / "proof_ab_kernel.json")
    report("proof_ab_paired.json", lambda: verify_paired_ab(rdir / "proof_ab_paired.json", args.min_pairs, paired("proof_ab_kernel.json")))

    # Further sets of pairs, what else each has to show, and the set that ran the same modules.
    for name, more, same_modules in (
        ("proof_ab_equal_ram.json", (verify_equal_ram, verify_guard), "proof_ab_paired.json"),
        ("proof_redis.json", (verify_equal_ram, verify_guard, verify_redis), "proof_ab_paired.json"),
        ("proof_ab_paired_worker_0.1.21.json", (), None),
        ("proof_ab_equal_ram_worker_0.1.21.json", (verify_equal_ram,), "proof_ab_paired_worker_0.1.21.json"),
    ):
        report(name, verify_paired_ab, rdir / name, args.min_pairs, None)
        for verify in more:
            report(f"  {name}: {verify.__name__.removeprefix('verify_')}", lambda: verify(paired(name)))
        if same_modules:
            report(f"  {name}: modules", lambda: verify_same_modules(paired(name), paired(same_modules), same_modules))

    report("repin.json", lambda: verify_repin(rdir / "repin.json", paired("proof_ab_paired.json").get("patched_ko_sha256")))
    report("kernel_tests.log", verify_kernel_tests_log, rdir / "kernel_tests.log", tests)
    report("kasan_lockdep.log", verify_kasan_lockdep_log, rdir / "kasan_lockdep.log", tests)
    report("virtax_suite.log", verify_suite_log, rdir / "virtax_suite.log")

    print_table(rows)

    if all_errors:
        print("\nVerification failures:")
        for artifact, errs in all_errors.items():
            for err in errs:
                print(f"  [{artifact}] {err}")
        return 1

    print("\nALL PROOF ARTIFACTS VERIFIED OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
