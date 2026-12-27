use std::time::{Duration, Instant};

use awayctl::audit::{run_audit, AuditSeverity, DEFAULT_WARN_LAYERS};
use awayctl::cli::{PriorityArg, PsiMetric};
use awayctl::metadata::{load_held_json_or_empty, parse_held_json, HeldMetadata};
use awayctl::psi::{MemoryPsi, PsiLine};
use awayctl::watch::{
    compute_thrash_rate, sync_live_keep, WatchAction, WatchConfig, WatchController,
};
use awayctl::{execute_priority, resolve_live_keep, resolve_priority_target, KeepSource};
use awayctl_sys::{AwayStats, HostHeld, MockControl, NO_LIMIT};

fn base_watch_config() -> WatchConfig {
    WatchConfig {
        min_keep_bytes: 128 * 1024 * 1024,
        max_keep_bytes: 1024 * 1024 * 1024,
        step_bytes: 128 * 1024 * 1024,
        psi_high: 10.0,
        psi_low: 1.0,
        psi_metric: PsiMetric::Full,
        thrash_high: Some(100.0),
        min_room_bytes: 256 * 1024 * 1024,
        cooldown: Duration::from_secs(5),
        interval: Duration::from_secs(1),
        dry_run: false,
    }
}

fn psi_sample(avg10: f64) -> MemoryPsi {
    MemoryPsi {
        some: PsiLine {
            avg10,
            ..Default::default()
        },
        full: PsiLine {
            avg10,
            ..Default::default()
        },
    }
}

fn held_sample(room_bytes: u64) -> HostHeld {
    HostHeld {
        in_memory: 512 * 1024 * 1024,
        put_away: 0,
        room: room_bytes,
        layers: 1,
        regions: 1,
    }
}

#[test]
fn resolve_priority_target_adversarial_cases() {
    let meta = parse_held_json(
        r#"{
            "mch_single": { "regions": [{ "name": "region-10" }] },
            "mch_mixed_empty": { "regions": [{ "name": "" }, { "name": "region-11" }] },
            "mch_only_empty": { "regions": [{ "name": "" }] },
            "mch_multi": { "regions": [{ "name": "region-1" }, { "name": "region-2" }] }
        }"#,
        "held.json",
    )
    .unwrap();

    // Empty string target passes through resolver, then fails cleanly in execute_priority.
    let (empty_target, from_mch) = resolve_priority_target("", &meta).unwrap();
    assert_eq!(empty_target, "");
    assert_eq!(from_mch, None);
    let mock = MockControl::default();
    assert!(execute_priority(&mock, &empty_target, PriorityArg::Query).is_err());

    // Unknown mch_* fails with clear error.
    let err_unknown = resolve_priority_target("mch_does_not_exist", &meta).unwrap_err();
    assert!(err_unknown.to_string().contains("not found in held.json"));

    // Multi-region machine fails with list of regions.
    let err_multi = resolve_priority_target("mch_multi", &meta).unwrap_err();
    let multi_msg = err_multi.to_string();
    assert!(multi_msg.contains("multiple memory regions"));
    assert!(multi_msg.contains("region-1"));
    assert!(multi_msg.contains("region-2"));

    // Machine with only empty region name fails.
    assert!(resolve_priority_target("mch_only_empty", &meta).is_err());

    // Machine with one empty and one valid region name resolves cleanly.
    assert_eq!(
        resolve_priority_target("mch_mixed_empty", &meta).unwrap(),
        ("region-11".to_string(), Some("mch_mixed_empty".to_string()))
    );

    // Raw region-* with missing held.json degrades gracefully.
    let (empty_meta, warn) =
        load_held_json_or_empty(std::path::Path::new("/nonexistent/held.json"));
    assert!(warn.is_some());
    assert_eq!(
        resolve_priority_target("region-42", &empty_meta).unwrap(),
        ("region-42".to_string(), None)
    );
    // mch_* with missing held.json fails explicitly.
    assert!(resolve_priority_target("mch_single", &empty_meta).is_err());
}

#[test]
fn watch_thrash_and_live_keep_sync_edge_cases() {
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_secs(2);

    // Zero dt returns None.
    assert_eq!(compute_thrash_rate(100, t0, 500, t0), None);
    // Negative dt (curr < prev) returns None.
    assert_eq!(compute_thrash_rate(100, t1, 500, t0), None);
    // Counter wrap / reset returns 0.0 (never panics or wraps huge).
    assert_eq!(compute_thrash_rate(u64::MAX, t0, 10, t1), Some(0.0));
    assert_eq!(compute_thrash_rate(500, t0, 100, t1), Some(0.0));
    // Normal positive rate.
    assert_eq!(compute_thrash_rate(100, t0, 300, t1), Some(100.0));

    // NO_LIMIT u64::MAX does not overwrite current keep.
    let fallback = 512 * 1024 * 1024;
    assert_eq!(sync_live_keep(fallback, Some(NO_LIMIT)), fallback);
    assert_eq!(sync_live_keep(fallback, None), fallback);
    assert_eq!(
        sync_live_keep(fallback, Some(256 * 1024 * 1024)),
        256 * 1024 * 1024
    );

    // thrash_high validation rejects 0, -0.0, negative, NaN, and infinities.
    for bad in [0.0, -0.0, -1.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut cfg = base_watch_config();
        cfg.thrash_high = Some(bad);
        assert!(
            cfg.validate().is_err(),
            "expected validate() error for thrash_high={bad}"
        );
    }

    // max_keep = NO_LIMIT rejected.
    let mut bad_max = base_watch_config();
    bad_max.max_keep_bytes = NO_LIMIT;
    assert!(bad_max.validate().is_err());

    // Exact thrash_high boundary triggers RelaxThrashGuard; NaN/Inf rates are ignored.
    let ctrl = WatchController::new(base_watch_config()).unwrap();
    let d_exact = ctrl.evaluate(
        t0,
        &psi_sample(20.0),
        &held_sample(1024 * 1024 * 1024),
        512 * 1024 * 1024,
        Some(100.0),
    );
    assert_eq!(d_exact.action, WatchAction::RelaxThrashGuard);
    assert_eq!(d_exact.new_keep_bytes, 640 * 1024 * 1024);

    let d_nan = ctrl.evaluate(
        t0,
        &psi_sample(20.0),
        &held_sample(1024 * 1024 * 1024),
        512 * 1024 * 1024,
        Some(f64::NAN),
    );
    assert_eq!(d_nan.action, WatchAction::Tighten);

    let d_inf = ctrl.evaluate(
        t0,
        &psi_sample(20.0),
        &held_sample(1024 * 1024 * 1024),
        512 * 1024 * 1024,
        Some(f64::INFINITY),
    );
    assert_eq!(d_inf.action, WatchAction::Tighten);

    // Synced live keep below min_keep or above max_keep does not panic or invert bounds.
    let d_below_min = ctrl.evaluate(
        t0,
        &psi_sample(20.0),
        &held_sample(1024 * 1024 * 1024),
        64 * 1024 * 1024,
        None,
    );
    assert_eq!(d_below_min.action, WatchAction::Hold);
    assert_eq!(d_below_min.new_keep_bytes, 64 * 1024 * 1024);

    let d_above_max = ctrl.evaluate(
        t0,
        &psi_sample(0.0),
        &held_sample(1024 * 1024 * 1024),
        2 * 1024 * 1024 * 1024,
        None,
    );
    assert_eq!(d_above_max.action, WatchAction::Hold);
    assert_eq!(d_above_max.new_keep_bytes, 2 * 1024 * 1024 * 1024);
}

#[test]
fn audit_pinned_exceeds_keep_boundary_matrix() {
    let keep = 256 * 1024 * 1024;
    let empty_held = HostHeld {
        in_memory: 0,
        put_away: 0,
        room: 1024 * 1024 * 1024,
        layers: 0,
        regions: 0,
    };

    // Case 1: in_memory == keep with pinned_regions > 0 -> NO warning.
    let eq_mock = MockControl {
        held: empty_held,
        away_stats: Some(AwayStats {
            keep_bytes: Some(keep),
            in_memory_bytes: keep,
            pinned_regions: 2,
            features: 3,
            ..Default::default()
        }),
        ..Default::default()
    };
    let eq_report = run_audit(
        &eq_mock,
        &HeldMetadata::default(),
        DEFAULT_WARN_LAYERS,
        Vec::new(),
    )
    .unwrap();
    assert!(eq_report.drain_ready);
    assert_eq!(eq_report.warning_count, 0);
    assert!(!eq_report
        .findings
        .iter()
        .any(|f| f.kind == "pinned_exceeds_keep"));

    // Case 2: in_memory > keep with pinned_regions == 0 -> NO warning.
    let unpinned_mock = MockControl {
        held: empty_held,
        away_stats: Some(AwayStats {
            keep_bytes: Some(keep),
            in_memory_bytes: keep + 4096,
            pinned_regions: 0,
            features: 3,
            ..Default::default()
        }),
        ..Default::default()
    };
    let unpinned_report = run_audit(
        &unpinned_mock,
        &HeldMetadata::default(),
        DEFAULT_WARN_LAYERS,
        Vec::new(),
    )
    .unwrap();
    assert!(unpinned_report.drain_ready);
    assert_eq!(unpinned_report.warning_count, 0);
    assert!(!unpinned_report
        .findings
        .iter()
        .any(|f| f.kind == "pinned_exceeds_keep"));

    // Case 3: in_memory > keep (by 1 byte) with pinned_regions > 0 -> non-fatal warning.
    let over_mock = MockControl {
        held: empty_held,
        away_stats: Some(AwayStats {
            keep_bytes: Some(keep),
            in_memory_bytes: keep + 1,
            pinned_regions: 1,
            features: 3,
            ..Default::default()
        }),
        ..Default::default()
    };
    let over_report = run_audit(
        &over_mock,
        &HeldMetadata::default(),
        DEFAULT_WARN_LAYERS,
        Vec::new(),
    )
    .unwrap();
    assert!(over_report.drain_ready);
    assert_eq!(over_report.blocker_count, 0);
    assert_eq!(over_report.warning_count, 1);
    assert!(over_report
        .findings
        .iter()
        .any(|f| f.kind == "pinned_exceeds_keep"
            && f.severity == AuditSeverity::Warning
            && f.message.contains("host in_memory (")
            && f.message.contains("exceeds keep ceiling (")
            && f.message
                .contains("soft ceiling may be engaged; no deadlock")));

    // Case 4: keep_bytes == None (NO_LIMIT) with pinned_regions > 0 -> NO warning.
    let no_limit_mock = MockControl {
        held: empty_held,
        away_stats: Some(AwayStats {
            keep_bytes: None,
            in_memory_bytes: u64::MAX,
            pinned_regions: 5,
            features: 3,
            ..Default::default()
        }),
        ..Default::default()
    };
    let nl_report = run_audit(
        &no_limit_mock,
        &HeldMetadata::default(),
        DEFAULT_WARN_LAYERS,
        Vec::new(),
    )
    .unwrap();
    assert!(nl_report.drain_ready);
    assert_eq!(nl_report.warning_count, 0);
}

#[test]
fn resolve_live_keep_and_priority_enotty_fallback() {
    let stock = MockControl {
        away_stats: None,
        priority_unsupported: true,
        ..Default::default()
    };
    let (k, src, stats) = resolve_live_keep(&stock, Some(1024 * 1024)).unwrap();
    assert_eq!(k, Some(1024 * 1024));
    assert_eq!(src, KeepSource::Config);
    assert!(stats.is_none());

    let (k_none, src_none, _) = resolve_live_keep(&stock, None).unwrap();
    assert_eq!(k_none, None);
    assert_eq!(src_none, KeepSource::None);

    let err = execute_priority(&stock, "region-1", PriorityArg::Pinned).unwrap_err();
    assert!(err.to_string().contains("REGION_PRIORITY(17)"));
    assert!(err.to_string().contains("-ENOTTY"));
}

#[test]
fn watch_dry_run_progresses_across_ticks_with_static_live_keep() {
    use awayctl_sys::VirtaxControl;

    let mut cfg = base_watch_config();
    cfg.dry_run = true;
    cfg.cooldown = Duration::from_secs(1);

    let mock = MockControl {
        held: held_sample(1024 * 1024 * 1024),
        away_stats: Some(AwayStats {
            keep_bytes: Some(512 * 1024 * 1024),
            features: 3,
            ..Default::default()
        }),
        ..Default::default()
    };

    let mut ctrl = WatchController::new(cfg.clone()).unwrap();
    let mut current_keep = 512 * 1024 * 1024;
    let t0 = Instant::now();

    // Tick 1: high PSI tightens simulated keep from 512 MiB -> 384 MiB.
    let live_keep_1 = mock.away_stats().unwrap().keep_bytes;
    if !ctrl.config().dry_run {
        current_keep = sync_live_keep(current_keep, live_keep_1);
    }
    let d1 = ctrl.evaluate(t0, &psi_sample(20.0), &mock.held, current_keep, None);
    assert_eq!(d1.action, WatchAction::Tighten);
    assert_eq!(d1.old_keep_bytes, 512 * 1024 * 1024);
    assert_eq!(d1.new_keep_bytes, 384 * 1024 * 1024);
    assert!(d1.dry_run);
    current_keep = d1.new_keep_bytes;
    ctrl.record_change(t0);

    // Tick 2: kernel still reports static 512 MiB; dry-run must keep progressing 384 MiB -> 256 MiB.
    let t1 = t0 + Duration::from_secs(2);
    let live_keep_2 = mock.away_stats().unwrap().keep_bytes;
    assert_eq!(live_keep_2, Some(512 * 1024 * 1024));
    if !ctrl.config().dry_run {
        current_keep = sync_live_keep(current_keep, live_keep_2);
    }
    let d2 = ctrl.evaluate(t1, &psi_sample(20.0), &mock.held, current_keep, None);
    assert_eq!(d2.action, WatchAction::Tighten);
    assert_eq!(d2.old_keep_bytes, 384 * 1024 * 1024);
    assert_eq!(d2.new_keep_bytes, 256 * 1024 * 1024);
    assert!(mock.with_put_away_calls().is_empty());

    // Confirm run_watch itself retains the dry_run guard before sync_live_keep.
    let watch_src = include_str!("../src/watch.rs");
    assert!(
        watch_src.contains("if !controller.config().dry_run {\n                current_keep = sync_live_keep(current_keep, live_keep_bytes);\n            }"),
        "watch.rs must guard sync_live_keep with !controller.config().dry_run"
    );
}
