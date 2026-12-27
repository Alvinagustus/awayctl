use std::collections::{BTreeMap, BTreeSet};

use awayctl_sys::{HostHeld, ListedRegion, PageRun, RegionsSnapshot, SysError, VirtaxControl};
use serde::{Deserialize, Serialize};

use crate::cli::TopSort;
use crate::metadata::{build_layer_stack, HeldMetadata};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionAttribution {
    pub region: String,
    pub machine_id: String,
    pub mapped_in_metadata: bool,
    pub own: String,
    pub memory: String,
    pub size_bytes: u64,
    pub held_bytes: u64,
    pub away_bytes: u64,
    pub priority: Option<String>,
    pub taken: bool,
    pub mapped: bool,
    pub unique_bytes: u64,
    pub shared_cow_bytes: u64,
    pub proportional_shared_bytes: u64,
    pub total_attributed_bytes: u64,
    pub layer_depth: usize,
    pub layers: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerAttribution {
    pub layer: String,
    pub total_bytes: u64,
    pub run_count: usize,
    pub runs: Vec<PageRun>,
    pub refcount: usize,
    pub is_shared: bool,
    pub classification: String,
    pub machines: Vec<String>,
    pub regions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reconciliation {
    pub kernel_in_memory_bytes: u64,
    pub kernel_put_away_bytes: u64,
    pub kernel_total_bytes: u64,
    pub kernel_room_bytes: u64,
    pub kernel_layers: u64,
    pub kernel_regions: u64,
    pub listed_regions: usize,
    pub duplicates_dropped: usize,
    pub region_count_drift: i64,
    pub sum_region_held_bytes: u64,
    pub sum_region_away_bytes: u64,
    pub sum_region_resident_bytes: u64,
    pub distinct_layers_queried: usize,
    pub dedup_holds_bytes: u64,
    pub holds_vs_kernel_delta_bytes: i128,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttributionReport {
    pub regions: Vec<RegionAttribution>,
    pub layers: Vec<LayerAttribution>,
    pub reconciliation: Reconciliation,
    pub warnings: Vec<String>,
}

/// Build byte-exact CoW shared vs unique attribution across all listed regions and layers,
/// reconciling deduplicated `HOLDS(8)` totals against `HELD(12)`.
pub fn build_attribution(
    control: &dyn VirtaxControl,
    meta: &HeldMetadata,
    mut warnings: Vec<String>,
) -> Result<AttributionReport, SysError> {
    let held: HostHeld = control.held()?;
    let snap: RegionsSnapshot = control.regions()?;

    if snap.duplicates_dropped > 0 {
        warnings.push(format!(
            "REGIONS pagination deduplicated {} duplicate entries during live snapshot",
            snap.duplicates_dropped
        ));
    }

    let mut region_stacks: Vec<(ListedRegion, String, bool, Vec<String>)> =
        Vec::with_capacity(snap.entries.len());
    let mut layer_refcounts: BTreeMap<String, usize> = BTreeMap::new();
    let mut layer_machines: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut layer_regions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for entry in snap.entries {
        let (machine_id, mapped_in_meta, stack) =
            build_layer_stack(&entry.region, &entry.own, meta);
        for layer in &stack {
            *layer_refcounts.entry(layer.clone()).or_insert(0) += 1;
            layer_machines
                .entry(layer.clone())
                .or_default()
                .insert(machine_id.clone());
            layer_regions
                .entry(layer.clone())
                .or_default()
                .insert(entry.region.clone());
        }
        region_stacks.push((entry, machine_id, mapped_in_meta, stack));
    }

    // Query HOLDS(8) exactly once per distinct layer.
    let mut layers: Vec<LayerAttribution> = Vec::with_capacity(layer_refcounts.len());
    let mut layer_totals: BTreeMap<String, (u64, usize)> = BTreeMap::new();
    let mut dedup_holds_bytes = 0u64;

    for (layer_name, refcount) in &layer_refcounts {
        let holds = match control.holds(layer_name) {
            Ok(h) => h,
            Err(SysError::Ioctl {
                op: "HOLDS",
                ref source,
            }) if source.kind() == std::io::ErrorKind::NotFound => {
                warnings.push(format!(
                    "layer '{layer_name}' vanished before HOLDS(8) (-ENOENT); skipping"
                ));
                continue;
            }
            Err(SysError::KernelFailure { op: "HOLDS", code }) => {
                warnings.push(format!(
                    "layer '{layer_name}' unavailable during HOLDS(8) (kernel failure code {code}); skipping"
                ));
                continue;
            }
            Err(err) => return Err(err),
        };
        dedup_holds_bytes = dedup_holds_bytes.saturating_add(holds.total_bytes);
        layer_totals.insert(layer_name.clone(), (holds.total_bytes, *refcount));

        let is_shared = *refcount > 1;
        let machines = layer_machines
            .remove(layer_name)
            .map(|s| s.into_iter().collect())
            .unwrap_or_default();
        let regions = layer_regions
            .remove(layer_name)
            .map(|s| s.into_iter().collect())
            .unwrap_or_default();

        layers.push(LayerAttribution {
            layer: layer_name.clone(),
            total_bytes: holds.total_bytes,
            run_count: holds.runs.len(),
            runs: holds.runs,
            refcount: *refcount,
            is_shared,
            classification: if is_shared {
                "shared".to_string()
            } else {
                "unique".to_string()
            },
            machines,
            regions,
        });
    }

    let mut regions: Vec<RegionAttribution> = Vec::with_capacity(region_stacks.len());
    let mut sum_region_held_bytes = 0u64;
    let mut sum_region_away_bytes = 0u64;
    let mut priority_supported = true;

    for (entry, machine_id, mapped_in_metadata, stack) in region_stacks {
        sum_region_held_bytes = sum_region_held_bytes.saturating_add(entry.held_bytes);
        sum_region_away_bytes = sum_region_away_bytes.saturating_add(entry.away_bytes);

        let priority = if priority_supported {
            match control.region_priority(&entry.region, None) {
                Ok(res) => Some(res.priority.to_string()),
                Err(SysError::Unsupported { .. }) => {
                    priority_supported = false;
                    None
                }
                Err(err) => {
                    warnings.push(format!(
                        "unable to query REGION_PRIORITY(17) for '{}': {err}",
                        entry.region
                    ));
                    None
                }
            }
        } else {
            None
        };

        let mut unique_bytes = 0u64;
        let mut shared_cow_bytes = 0u64;
        let mut proportional_shared_bytes = 0u64;

        for layer_name in &stack {
            if let Some(&(layer_bytes, refcount)) = layer_totals.get(layer_name) {
                if refcount <= 1 {
                    unique_bytes = unique_bytes.saturating_add(layer_bytes);
                } else {
                    shared_cow_bytes = shared_cow_bytes.saturating_add(layer_bytes);
                    proportional_shared_bytes =
                        proportional_shared_bytes.saturating_add(layer_bytes / refcount as u64);
                }
            }
        }

        let layer_depth = stack.len();
        regions.push(RegionAttribution {
            region: entry.region,
            machine_id,
            mapped_in_metadata,
            own: entry.own,
            memory: entry.memory,
            size_bytes: entry.size_bytes,
            held_bytes: entry.held_bytes,
            away_bytes: entry.away_bytes,
            priority,
            taken: entry.taken,
            mapped: entry.mapped,
            unique_bytes,
            shared_cow_bytes,
            proportional_shared_bytes,
            total_attributed_bytes: unique_bytes.saturating_add(shared_cow_bytes),
            layer_depth,
            layers: stack,
        });
    }

    let kernel_total_bytes = held.in_memory.saturating_add(held.put_away);
    let listed_regions = regions.len();
    let region_count_drift = listed_regions as i64 - held.regions as i64;
    if region_count_drift != 0 {
        warnings.push(format!(
            "region count drift detected: listed={listed_regions}, kernel_held={}",
            held.regions
        ));
    }

    let reconciliation = Reconciliation {
        kernel_in_memory_bytes: held.in_memory,
        kernel_put_away_bytes: held.put_away,
        kernel_total_bytes,
        kernel_room_bytes: held.room,
        kernel_layers: held.layers,
        kernel_regions: held.regions,
        listed_regions,
        duplicates_dropped: snap.duplicates_dropped,
        region_count_drift,
        sum_region_held_bytes,
        sum_region_away_bytes,
        sum_region_resident_bytes: sum_region_held_bytes.saturating_add(sum_region_away_bytes),
        distinct_layers_queried: layers.len(),
        dedup_holds_bytes,
        holds_vs_kernel_delta_bytes: dedup_holds_bytes as i128 - kernel_total_bytes as i128,
    };

    layers.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.layer.cmp(&b.layer))
    });

    Ok(AttributionReport {
        regions,
        layers,
        reconciliation,
        warnings,
    })
}

pub fn sort_regions(regions: &mut [RegionAttribution], sort_by: TopSort) {
    match sort_by {
        TopSort::Held => regions.sort_by(|a, b| {
            b.held_bytes
                .cmp(&a.held_bytes)
                .then_with(|| a.region.cmp(&b.region))
        }),
        TopSort::Away => regions.sort_by(|a, b| {
            b.away_bytes
                .cmp(&a.away_bytes)
                .then_with(|| a.region.cmp(&b.region))
        }),
        TopSort::Unique => regions.sort_by(|a, b| {
            b.unique_bytes
                .cmp(&a.unique_bytes)
                .then_with(|| a.region.cmp(&b.region))
        }),
        TopSort::Total => regions.sort_by(|a, b| {
            let ta = a.held_bytes.saturating_add(a.away_bytes);
            let tb = b.held_bytes.saturating_add(b.away_bytes);
            tb.cmp(&ta).then_with(|| a.region.cmp(&b.region))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::parse_held_json;
    use awayctl_sys::{LayerHolds, MockControl, PageRun};

    fn make_holds(layer: &str, bytes: u64) -> LayerHolds {
        LayerHolds {
            layer: layer.to_string(),
            runs: vec![PageRun {
                from: 0,
                size_bytes: bytes,
            }],
            total_bytes: bytes,
        }
    }

    #[test]
    fn single_vm_has_all_unique_bytes_and_exact_reconciliation() {
        let mut mock = MockControl {
            held: HostHeld {
                in_memory: 16384,
                put_away: 4096,
                room: 1024 * 1024,
                layers: 2,
                regions: 1,
            },
            regions: vec![ListedRegion {
                region: "reg-1".into(),
                own: "lay-own-1".into(),
                memory: "mem-1".into(),
                size_bytes: 65536,
                held_bytes: 16384,
                away_bytes: 4096,
                taken: true,
                mapped: true,
            }],
            ..Default::default()
        };
        mock.holds
            .insert("lay-own-1".into(), make_holds("lay-own-1", 12288));
        mock.holds
            .insert("lay-base".into(), make_holds("lay-base", 8192));

        let meta = parse_held_json(
            r#"{
                "mch_one": {
                    "regions": [
                        { "name": "reg-1", "own": "lay-own-1", "under": ["lay-base"] }
                    ]
                }
            }"#,
            "held.json",
        )
        .unwrap();

        let report = build_attribution(&mock, &meta, Vec::new()).unwrap();
        assert_eq!(report.regions.len(), 1);
        let r = &report.regions[0];
        assert_eq!(r.machine_id, "mch_one");
        assert_eq!(r.unique_bytes, 20480);
        assert_eq!(r.shared_cow_bytes, 0);
        assert_eq!(r.proportional_shared_bytes, 0);
        assert_eq!(r.layer_depth, 2);
        assert_eq!(report.reconciliation.dedup_holds_bytes, 20480);
        assert_eq!(report.reconciliation.holds_vs_kernel_delta_bytes, 0);
        assert_eq!(report.reconciliation.region_count_drift, 0);
    }

    #[test]
    fn sibling_vms_deduplicate_shared_ancestor_layer() {
        let mut mock = MockControl {
            held: HostHeld {
                in_memory: 24576,
                put_away: 0,
                room: 1024 * 1024,
                layers: 3,
                regions: 2,
            },
            regions: vec![
                ListedRegion {
                    region: "reg-a".into(),
                    own: "lay-a".into(),
                    memory: "mem-a".into(),
                    size_bytes: 65536,
                    held_bytes: 12288,
                    away_bytes: 0,
                    taken: true,
                    mapped: true,
                },
                ListedRegion {
                    region: "reg-b".into(),
                    own: "lay-b".into(),
                    memory: "mem-b".into(),
                    size_bytes: 65536,
                    held_bytes: 12288,
                    away_bytes: 0,
                    taken: true,
                    mapped: true,
                },
            ],
            ..Default::default()
        };
        mock.holds.insert("lay-a".into(), make_holds("lay-a", 4096));
        mock.holds.insert("lay-b".into(), make_holds("lay-b", 4096));
        mock.holds
            .insert("lay-shared".into(), make_holds("lay-shared", 16384));

        let meta = parse_held_json(
            r#"{
                "mch_a": { "regions": [{ "name": "reg-a", "own": "lay-a", "under": ["lay-shared"] }] },
                "mch_b": { "regions": [{ "name": "reg-b", "own": "lay-b", "under": ["lay-shared"] }] }
            }"#,
            "held.json",
        )
        .unwrap();

        let report = build_attribution(&mock, &meta, Vec::new()).unwrap();
        assert_eq!(report.reconciliation.distinct_layers_queried, 3);
        assert_eq!(report.reconciliation.dedup_holds_bytes, 24576);
        assert_eq!(report.reconciliation.holds_vs_kernel_delta_bytes, 0);

        let shared = report
            .layers
            .iter()
            .find(|l| l.layer == "lay-shared")
            .unwrap();
        assert!(shared.is_shared);
        assert_eq!(shared.refcount, 2);
        assert_eq!(shared.classification, "shared");
        assert_eq!(shared.machines, vec!["mch_a", "mch_b"]);

        for reg in &report.regions {
            assert_eq!(reg.unique_bytes, 4096);
            assert_eq!(reg.shared_cow_bytes, 16384);
            assert_eq!(reg.proportional_shared_bytes, 8192);
            assert_eq!(reg.total_attributed_bytes, 20480);
        }
    }

    #[test]
    fn unmapped_region_falls_back_to_own_layer() {
        let mut mock = MockControl {
            held: HostHeld {
                in_memory: 8192,
                put_away: 0,
                room: 1024,
                layers: 1,
                regions: 1,
            },
            regions: vec![ListedRegion {
                region: "reg-orphan".into(),
                own: "lay-orphan".into(),
                memory: "mem-x".into(),
                size_bytes: 8192,
                held_bytes: 8192,
                away_bytes: 0,
                taken: false,
                mapped: false,
            }],
            ..Default::default()
        };
        mock.holds
            .insert("lay-orphan".into(), make_holds("lay-orphan", 8192));

        let report = build_attribution(&mock, &HeldMetadata::default(), Vec::new()).unwrap();
        assert_eq!(report.regions[0].machine_id, "unmapped");
        assert!(!report.regions[0].mapped_in_metadata);
        assert_eq!(report.regions[0].unique_bytes, 8192);
        assert_eq!(report.reconciliation.holds_vs_kernel_delta_bytes, 0);
    }

    #[test]
    fn skips_vanished_layer_on_enoent_with_warning() {
        struct VanishingControl;
        impl VirtaxControl for VanishingControl {
            fn held(&self) -> Result<HostHeld, SysError> {
                Ok(HostHeld {
                    in_memory: 0,
                    put_away: 0,
                    room: 4096,
                    layers: 0,
                    regions: 1,
                })
            }
            fn regions(&self) -> Result<RegionsSnapshot, SysError> {
                Ok(RegionsSnapshot {
                    entries: vec![ListedRegion {
                        region: "reg-gone".into(),
                        own: "lay-gone".into(),
                        memory: "mem-gone".into(),
                        size_bytes: 4096,
                        held_bytes: 0,
                        away_bytes: 0,
                        taken: false,
                        mapped: false,
                    }],
                    kernel_total: 1,
                    duplicates_dropped: 0,
                })
            }
            fn holds(&self, _layer: &str) -> Result<awayctl_sys::LayerHolds, SysError> {
                Err(SysError::Ioctl {
                    op: "HOLDS",
                    source: std::io::Error::new(std::io::ErrorKind::NotFound, "no such layer"),
                })
            }
            fn put_away(
                &self,
                _backing_file: &str,
                _keep_bytes: Option<u64>,
            ) -> Result<awayctl_sys::PutAwayResult, SysError> {
                unreachable!()
            }
            fn region_priority(
                &self,
                _region: &str,
                _priority: Option<awayctl_sys::RegionPriority>,
            ) -> Result<awayctl_sys::PriorityResult, SysError> {
                Err(SysError::Unsupported {
                    op: "REGION_PRIORITY",
                })
            }
            fn away_stats(&self) -> Result<awayctl_sys::AwayStats, SysError> {
                Err(SysError::Unsupported { op: "AWAY_STATS" })
            }
        }

        let report =
            build_attribution(&VanishingControl, &HeldMetadata::default(), Vec::new()).unwrap();
        assert!(report.layers.is_empty());
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("lay-gone") && w.contains("-ENOENT")));
    }

    #[test]
    fn queries_region_priority_and_stops_on_unsupported() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingUnsupportedControl {
            prio_calls: AtomicUsize,
        }
        impl VirtaxControl for CountingUnsupportedControl {
            fn held(&self) -> Result<HostHeld, SysError> {
                Ok(HostHeld {
                    in_memory: 8192,
                    put_away: 0,
                    room: 4096,
                    layers: 2,
                    regions: 2,
                })
            }
            fn regions(&self) -> Result<RegionsSnapshot, SysError> {
                Ok(RegionsSnapshot {
                    entries: vec![
                        ListedRegion {
                            region: "reg-1".into(),
                            own: "lay-1".into(),
                            memory: "mem-1".into(),
                            size_bytes: 4096,
                            held_bytes: 4096,
                            away_bytes: 0,
                            taken: true,
                            mapped: true,
                        },
                        ListedRegion {
                            region: "reg-2".into(),
                            own: "lay-2".into(),
                            memory: "mem-2".into(),
                            size_bytes: 4096,
                            held_bytes: 4096,
                            away_bytes: 0,
                            taken: true,
                            mapped: true,
                        },
                    ],
                    kernel_total: 2,
                    duplicates_dropped: 0,
                })
            }
            fn holds(&self, layer: &str) -> Result<awayctl_sys::LayerHolds, SysError> {
                Ok(awayctl_sys::LayerHolds {
                    layer: layer.into(),
                    runs: Vec::new(),
                    total_bytes: 4096,
                })
            }
            fn put_away(
                &self,
                _backing_file: &str,
                _keep_bytes: Option<u64>,
            ) -> Result<awayctl_sys::PutAwayResult, SysError> {
                unreachable!()
            }
            fn region_priority(
                &self,
                _region: &str,
                _priority: Option<awayctl_sys::RegionPriority>,
            ) -> Result<awayctl_sys::PriorityResult, SysError> {
                self.prio_calls.fetch_add(1, Ordering::SeqCst);
                Err(SysError::Unsupported {
                    op: "REGION_PRIORITY",
                })
            }
            fn away_stats(&self) -> Result<awayctl_sys::AwayStats, SysError> {
                Err(SysError::Unsupported { op: "AWAY_STATS" })
            }
        }

        let stock = CountingUnsupportedControl {
            prio_calls: AtomicUsize::new(0),
        };
        let stock_report = build_attribution(&stock, &HeldMetadata::default(), Vec::new()).unwrap();
        assert_eq!(stock.prio_calls.load(Ordering::SeqCst), 1);
        assert!(stock_report.regions.iter().all(|r| r.priority.is_none()));
        assert!(stock_report.warnings.is_empty());

        let patched = MockControl {
            held: HostHeld {
                in_memory: 8192,
                put_away: 0,
                room: 4096,
                layers: 2,
                regions: 2,
            },
            regions: vec![
                ListedRegion {
                    region: "reg-pin".into(),
                    own: "lay-p".into(),
                    memory: "mem-p".into(),
                    size_bytes: 4096,
                    held_bytes: 4096,
                    away_bytes: 0,
                    taken: true,
                    mapped: true,
                },
                ListedRegion {
                    region: "reg-bulk".into(),
                    own: "lay-b".into(),
                    memory: "mem-b".into(),
                    size_bytes: 4096,
                    held_bytes: 4096,
                    away_bytes: 0,
                    taken: true,
                    mapped: true,
                },
            ],
            ..Default::default()
        };
        patched
            .region_priorities
            .borrow_mut()
            .insert("reg-pin".into(), awayctl_sys::RegionPriority::Pinned);
        patched
            .region_priorities
            .borrow_mut()
            .insert("reg-bulk".into(), awayctl_sys::RegionPriority::Bulk);

        let patched_report =
            build_attribution(&patched, &HeldMetadata::default(), Vec::new()).unwrap();
        let prio_pin = patched_report
            .regions
            .iter()
            .find(|r| r.region == "reg-pin")
            .unwrap()
            .priority
            .as_deref();
        let prio_bulk = patched_report
            .regions
            .iter()
            .find(|r| r.region == "reg-bulk")
            .unwrap()
            .priority
            .as_deref();
        assert_eq!(prio_pin, Some("pinned"));
        assert_eq!(prio_bulk, Some("bulk"));
    }
}
