use std::mem::{offset_of, size_of};

use awayctl_sys::{
    AbiAwayStats, AbiRegionPriority, AwayStats, MockControl, RegionPriority, SysError,
    VirtaxControl, FEATURE_AWAY_STATS, FEATURE_TIERED_EVICTION, NAME_LEN, NO_LIMIT, PAGE_SIZE,
    PRIORITY_BULK, PRIORITY_HIGH, PRIORITY_NORMAL, PRIORITY_PINNED, PRIORITY_QUERY,
};

#[test]
fn abi_away_stats_ignores_nonzero_reserved_and_decodes_bounds() {
    let raw = AbiAwayStats {
        keep_bytes: 0,
        in_memory_bytes: PAGE_SIZE,
        put_away_bytes: 2 * PAGE_SIZE,
        room_bytes: 10 * PAGE_SIZE,
        pages_evicted: u64::MAX,
        pages_brought_in: 0,
        bring_faults: 123,
        evict_skips_pinned: 45,
        evict_passes_bulk: 6,
        evict_passes_normal: 7,
        evict_passes_high: 8,
        pinned_regions: 2,
        bulk_regions: 3,
        features: FEATURE_TIERED_EVICTION | FEATURE_AWAY_STATS,
        reserved: 0xDEAD_BEEF,
    };

    let stats = AwayStats::from(raw);
    assert_eq!(stats.keep_bytes, Some(0));
    assert_eq!(stats.in_memory_bytes, PAGE_SIZE);
    assert_eq!(stats.put_away_bytes, 2 * PAGE_SIZE);
    assert_eq!(stats.room_bytes, 10 * PAGE_SIZE);
    assert_eq!(stats.pages_evicted, u64::MAX);
    assert_eq!(stats.pages_brought_in, 0);
    assert_eq!(stats.bring_faults, 123);
    assert_eq!(stats.evict_skips_pinned, 45);
    assert_eq!(stats.evict_passes_bulk, 6);
    assert_eq!(stats.evict_passes_normal, 7);
    assert_eq!(stats.evict_passes_high, 8);
    assert_eq!(stats.pinned_regions, 2);
    assert_eq!(stats.bulk_regions, 3);
    assert_eq!(stats.features, 3);
    assert!(stats.has_tiered_eviction());
    assert!(stats.has_away_stats());

    let no_limit = AbiAwayStats {
        keep_bytes: NO_LIMIT,
        features: 0,
        reserved: u32::MAX,
        ..Default::default()
    };
    let nl_stats = AwayStats::from(no_limit);
    assert_eq!(nl_stats.keep_bytes, None);
    assert!(!nl_stats.has_tiered_eviction());
    assert!(!nl_stats.has_away_stats());
}

#[test]
fn abi_away_stats_feature_bits_are_independent() {
    let only_tiered = AwayStats::from(AbiAwayStats {
        features: FEATURE_TIERED_EVICTION,
        ..Default::default()
    });
    assert!(only_tiered.has_tiered_eviction());
    assert!(!only_tiered.has_away_stats());

    let only_stats = AwayStats::from(AbiAwayStats {
        features: FEATURE_AWAY_STATS,
        ..Default::default()
    });
    assert!(!only_stats.has_tiered_eviction());
    assert!(only_stats.has_away_stats());

    let unknown_high_bits = AwayStats::from(AbiAwayStats {
        features: 0xFFFF_FFFC,
        ..Default::default()
    });
    assert!(!unknown_high_bits.has_tiered_eviction());
    assert!(!unknown_high_bits.has_away_stats());
}

#[test]
fn abi_region_priority_layout_and_reserved_field() {
    assert_eq!(size_of::<AbiRegionPriority>(), 80);
    assert_eq!(offset_of!(AbiRegionPriority, region), 0);
    assert_eq!(offset_of!(AbiRegionPriority, priority), 64);
    assert_eq!(offset_of!(AbiRegionPriority, previous), 68);
    assert_eq!(offset_of!(AbiRegionPriority, failure), 72);
    assert_eq!(offset_of!(AbiRegionPriority, reserved), 76);

    let req = AbiRegionPriority {
        region: [0u8; NAME_LEN],
        priority: PRIORITY_PINNED,
        previous: PRIORITY_NORMAL,
        failure: 0,
        reserved: 0xCAFE_BABE,
    };
    assert_eq!(req.priority, PRIORITY_PINNED);
    assert_eq!(req.previous, PRIORITY_NORMAL);
    assert_eq!(req.reserved, 0xCAFE_BABE);
}

#[test]
fn region_priority_rejects_invalid_u32_and_string_values() {
    assert_eq!(
        RegionPriority::from_u32(PRIORITY_BULK).unwrap(),
        RegionPriority::Bulk
    );
    assert_eq!(
        RegionPriority::from_u32(PRIORITY_NORMAL).unwrap(),
        RegionPriority::Normal
    );
    assert_eq!(
        RegionPriority::from_u32(PRIORITY_HIGH).unwrap(),
        RegionPriority::High
    );
    assert_eq!(
        RegionPriority::from_u32(PRIORITY_PINNED).unwrap(),
        RegionPriority::Pinned
    );

    for bad in [4u32, 5, 100, u32::MAX - 1, PRIORITY_QUERY] {
        assert!(
            matches!(
                RegionPriority::from_u32(bad),
                Err(SysError::KernelFailure {
                    op: "REGION_PRIORITY",
                    code
                }) if code == bad
            ),
            "expected KernelFailure for raw priority {bad}"
        );
    }

    for bad_str in [
        "", "   ", "-1", "4", "99", "pin", "urgent", "query", "bulk\0",
    ] {
        assert!(
            bad_str.parse::<RegionPriority>().is_err(),
            "expected parse error for '{bad_str}'"
        );
    }
}

#[test]
fn enotty_fallback_behavior_on_stock_abi_v2_mock() {
    let stock = MockControl {
        away_stats: None,
        priority_unsupported: true,
        ..Default::default()
    };

    assert!(matches!(
        stock.away_stats(),
        Err(SysError::Unsupported { op: "AWAY_STATS" })
    ));
    assert!(matches!(
        stock.region_priority("region-1", Some(RegionPriority::Pinned)),
        Err(SysError::Unsupported {
            op: "REGION_PRIORITY"
        })
    ));
    assert!(matches!(
        stock.region_priority("region-1", None),
        Err(SysError::Unsupported {
            op: "REGION_PRIORITY"
        })
    ));
    // Invalid name validation runs before Unsupported check.
    assert!(matches!(
        stock.region_priority("", Some(RegionPriority::Bulk)),
        Err(SysError::InvalidName { .. })
    ));
    assert!(matches!(
        stock.region_priority("bad\0name", None),
        Err(SysError::InvalidName { .. })
    ));
}
